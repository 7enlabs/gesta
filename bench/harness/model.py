#!/usr/bin/env python3
"""Drive the harness tasks with a real language model, and price what it takes.

The harness proves the checks can pass and can fail, using a static reference answer. It says
nothing about what a model does, and docs/harness.md has said so since it was written: "No task
drives a language model". A project that claims to be for agents and never measured an agent has a
claim, not evidence.

This runs each task's goal through a model, executes the commands it asks for in a fresh
repository, and grades the result with the task's own checks. It reports the three figures the study
named as the missing ones: solved, tokens, seconds.

Token counts come from the provider usage field, not from bytes divided by four. The estimate was
honest for comparing static answers; it is not honest for a model, because a token is a token and
the provider bills them.

Run:

    OPENROUTER_API_KEY=... python3 bench/harness/model.py --model <model>

Nothing here reads a credential from a file or prints one. The key arrives in the environment and
leaves in the request header.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import tasks as task_mod  # noqa: E402

PROJECT = os.path.dirname(os.path.dirname(HERE))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))
ENDPOINT = os.environ.get("GESTA_MODEL_ENDPOINT", "https://openrouter.ai/api/v1/chat/completions")

SYSTEM = (
    "You are working in an empty directory on a Unix shell. The version-control tool available is "
    "`gesta`, a git-like tool. You have sh, printf, cat, grep.\n\n"
    "Answer with shell commands only, one per line, no prose and no markdown fences. Use "
    "`gesta --help` or `gesta <command> --help` as your first line if you need to learn the commands."
)

MAX_EMPTY_REPLIES = 3
MAX_TURNS = 6


def _env(gesta_bin: str, log_dir: str = "") -> dict:
    """The environment a task shell gets: the binary on PATH, nothing else changed.

    `GESTA_TASK_LOG` is the one addition, and it exists because a task needed somewhere to write that
    a stash had been saved: inside the working tree it would be removed by the reset the stash
    performs, and one directory up it landed in the system temp directory, shared by every task and
    every run. A check that reads a file from there passes on a leftover from a previous run, which
    is how a task scored "solved" for a model that answered with nothing. One fresh directory per
    task, named by the environment, keeps the evidence where only this attempt can write it.
    """
    e = dict(os.environ)
    e["PATH"] = os.path.dirname(os.path.abspath(gesta_bin)) + os.pathsep + e.get("PATH", "")
    if log_dir:
        e["GESTA_TASK_LOG"] = log_dir
    return e


def call_model(key: str, model: str, messages: list, timeout: int = 120):
    """One request. Returns the reply and the token counts the provider reported."""
    body = json.dumps(
        {
            "model": model,
            "messages": messages,
            "temperature": 0,
            # A reasoning model spends completion tokens thinking before it writes anything, and
            # 400 was spent entirely on reasoning: finish_reason "length", content null, six turns
            # of an empty reply. Measured against nvidia/nemotron-3.5-lightning, whose usage
            # reported 60 completion tokens and 60 of them in reasoning_tokens.
            "max_tokens": 2000,
        }
    ).encode()
    req = urllib.request.Request(
        ENDPOINT,
        data=body,
        headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        doc = json.load(r)
    text = doc["choices"][0]["message"].get("content") or ""
    usage = doc.get("usage") or {}
    return (
        text,
        int(usage.get("prompt_tokens") or 0),
        int(usage.get("completion_tokens") or 0),
    )


# A free provider rate-limits per minute and says so with a status code, not with a wrong answer.
# Measured on particle-ai/particle-1:free, six of eight tasks ended in 429 and the report counted all
# six as unsolved, which is a statement about the provider's queue and not about the model or the tool.
TRANSIENT_STATUS = (408, 425, 429, 500, 502, 503, 504)


def is_transient(exc: BaseException) -> bool:
    """Whether the failure says nothing about the model's answer."""
    if isinstance(exc, urllib.error.HTTPError):
        return exc.code in TRANSIENT_STATUS
    # A dropped connection or a read timeout is the network, not a wrong answer.
    return isinstance(exc, (urllib.error.URLError, TimeoutError, ConnectionError))


def call_model_retrying(key: str, model: str, messages: list, attempts: int = 4, timeout: int = 120):
    """`call_model`, retrying only the failures that are not an answer.

    Backs off 2, 4, 8 seconds. A 429 that persists past four attempts is still reported, because a
    provider that never answers is a fact about the run, not something to hide.
    """
    delay = 2.0
    last = None
    for n in range(attempts):
        try:
            return call_model(key, model, messages, timeout=timeout)
        except BaseException as exc:  # noqa: BLE001 - classified below
            last = exc
            if not is_transient(exc) or n == attempts - 1:
                raise
            time.sleep(delay)
            delay *= 2
    raise last  # pragma: no cover - the loop either returns or raises


def commands_from(reply: str) -> list:
    """The shell lines in a reply, and nothing that is not one.

    The harness used to take every non-blank line of the reply. A model that answered with prose
    therefore had its sentences run as commands: a missing binary per line, an error per line, and a
    turn of the model's budget spent reading failures it had not caused. It also kept the info string
    of a fenced block as a command, so a reply opening with ```bash tried to run `bash` with the block
    as its stdin.

    Two passes, in order:

    1. If the reply has fenced blocks, only their contents are commands. The system prompt asks for no
       fences; a model that adds them anyway is still answering in commands, so the block wins.
    2. Otherwise a line counts when it starts with `$ ` or its first word is a program this harness
       can expect on the PATH. Noun phrases and explanations are dropped, which is the point: an
       attempt that issued no command has to be scored as no command, not as a wall of shell errors.

    What is dropped is returned beside the commands by `commands_and_rejects`, so a run can say how
    much of a reply was narration.
    """
    return commands_and_rejects(reply)[0]


# Programs a task can reasonably need. Deliberately not "any word": the cost of admitting prose is a
# turn of noise, and the cost of admitting one program too few is a legitimate command dropped.
PROGRAMS = (
    "gesta git sh bash zsh printf echo cat ls cd pwd rm cp mv mkdir touch chmod "
    "test grep egrep head tail sed awk python3 python wc sort uniq diff find xargs cut tr "
    "base64 tar gzip gunzip true false sleep env export set unset source"
).split()


def commands_and_rejects(reply: str) -> tuple:
    """The commands in a reply, and the lines that were narration rather than commands."""
    lines = [raw.strip() for raw in reply.splitlines()]
    fenced = []
    in_block = False
    for line in lines:
        if line.startswith("```"):
            # The opening fence carries a language tag on some models; it is never a command.
            in_block = not in_block
            continue
        if in_block:
            fenced.append(line)
    pool = fenced if fenced else lines

    out = []
    rejected = []
    for line in pool:
        if not line or line.startswith("#"):
            continue
        body = line[2:].strip() if line.startswith("$ ") else line
        if not body:
            continue
        first = body.split()[0]
        if body != line or first in PROGRAMS:
            out.append(body)
        else:
            rejected.append(body)
    return out, rejected


def build_repo(task, gesta_bin: str, workdir: str, log_dir: str = "") -> None:
    for line in task.setup:
        subprocess.run(
            line, shell=True, cwd=workdir, env=_env(gesta_bin, log_dir), capture_output=True, timeout=120
        )


def run_line(line: str, workdir: str, gesta_bin: str, budget: int, log_dir: str = ""):
    try:
        p = subprocess.run(
            line, shell=True, cwd=workdir, env=_env(gesta_bin, log_dir),
            capture_output=True, text=True, errors="replace", timeout=budget,
        )
        return p.returncode, (p.stdout or "") + (p.stderr or "")
    except subprocess.TimeoutExpired:
        return -1, "<timeout>"


def grade(task, workdir: str, gesta_bin: str, log_dir: str = "", commands: list = ()):
    """All the task's checks, stopping at the first that fails so the reply can name it.

    `commands` is every line actually run in this attempt. A task can require some of them, for work
    whose result is indistinguishable from the starting state - a stash saved and popped leaves the
    tree exactly as it was. Files cannot carry that evidence: the model can write any file the checks
    can read, and one did. The transcript it cannot write, because the harness writes it.
    """
    for check in task.checks:
        p = subprocess.run(
            check, shell=True, cwd=workdir, env=_env(gesta_bin, log_dir),
            capture_output=True, text=True, errors="replace", timeout=120,
        )
        if p.returncode != 0:
            return False, check
    for pattern in task.needs:
        if not any(re.search(pattern, line) for line in commands):
            return False, "no command matched " + pattern
    return True, ""


def attempt(task, key: str, model: str, gesta_bin: str, verbose: bool) -> dict:
    """One task, up to MAX_TURNS corrections. The result is a row in the report."""
    workdir = tempfile.mkdtemp(prefix="m-" + task.name[:12] + "-")
    log_dir = tempfile.mkdtemp(prefix="m-log-" + task.name[:12] + "-")
    prompt_tokens = completion_tokens = 0
    started = time.monotonic()
    solved = False
    turns = 0
    ran: list = []
    try:
        build_repo(task, gesta_bin, workdir, log_dir)
        messages = [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": "Task: " + task.goal},
        ]
        # A reply with no commands is not an attempt: a reasoning model can spend its whole
        # completion budget thinking and return the empty string, and counting that against the six
        # attempts spent half a task's budget on the provider. Bounded anyway, so a model that never
        # answers ends the task instead of looping.
        empty_replies = 0
        max_turns = task.max_turns if task.max_turns else MAX_TURNS
        budget_of_turns = max_turns + MAX_EMPTY_REPLIES
        for _ in range(budget_of_turns):
            if empty_replies > MAX_EMPTY_REPLIES:
                break
            turns += 1
            try:
                reply, pt, ct = call_model_retrying(key, model, messages)
            except Exception as exc:  # noqa: BLE001 - unreachable provider is a result
                detail = ""
                if isinstance(exc, urllib.error.HTTPError):
                    detail = exc.read().decode("utf-8", "replace")[:200]
                return {
                    "task": task.name,
                    "solved": False,
                    # `provider` means the run says nothing about the model: keep it out of the pass
                    # rate so a rate-limited queue is not read as an incapable model.
                    "error_kind": "provider" if is_transient(exc) else "request",
                    "error": (detail or (type(exc).__name__ + ": " + str(exc)))[:240],
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "tokens": prompt_tokens + completion_tokens,
                    "seconds": round(time.monotonic() - started, 2),
                    "turns": turns,
                }
            prompt_tokens += pt
            completion_tokens += ct
            cmds = commands_from(reply)
            if verbose:
                print("\n    turn %d: %s" % (turns, cmds), file=sys.stderr)

            # Run the commands FIRST, then grade. Grading before running meant a model that
            # answered correctly on turn 1 was never executed: it saw "still failing" for work it had
            # just written, and the next turns were spent re-reading help. Measured on
            # nvidia/nemotron-3.5-lightning, whose turn 2 was exactly the reference answer.
            outputs = []
            ran.extend(cmds)
            for line in cmds:
                _rc, out = run_line(line, workdir, gesta_bin, task.budget, log_dir)
                outputs.append(("$ " + line + "\n" + out[-600:]).rstrip())

            ok, failed = grade(task, workdir, gesta_bin, log_dir, ran)
            if ok:
                solved = True
                break
            messages.append({"role": "assistant", "content": reply})
            feedback = "Output:\n" + "\n\n".join(outputs)
            if failed:
                feedback += "\n\nStill failing: " + failed
            messages.append({"role": "user", "content": feedback})

        if not solved:
            ok, _ = grade(task, workdir, gesta_bin, log_dir, ran)
            solved = ok
    finally:
        shutil.rmtree(workdir, ignore_errors=True)
        shutil.rmtree(log_dir, ignore_errors=True)

    return {
        "task": task.name,
        "solved": solved,
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "tokens": prompt_tokens + completion_tokens,
        "seconds": round(time.monotonic() - started, 2),
        "turns": turns,
    }


def main(argv: list) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--gesta", default=GESTA)
    ap.add_argument("--tasks", default="", help="comma separated names, empty for all")
    ap.add_argument("--only-first", action="store_true")
    ap.add_argument("--verbose", action="store_true")
    ap.add_argument("--out", default="")
    args = ap.parse_args(argv[1:])

    key = os.environ.get("OPENROUTER_API_KEY") or os.environ.get("GESTA_MODEL_KEY")
    if not key:
        print(
            "no key: set OPENROUTER_API_KEY (or GESTA_MODEL_KEY). This driver never reads a "
            "key from a file and never prints one.",
            file=sys.stderr,
        )
        return 2
    if not os.path.exists(args.gesta):
        print("no binary at " + args.gesta, file=sys.stderr)
        return 2

    chosen = list(task_mod.TASKS)
    if args.tasks:
        names = set(n.strip() for n in args.tasks.split(",") if n.strip())
        chosen = [t for t in chosen if t.name in names]
    if args.only_first:
        chosen = chosen[:1]

    results = []
    for task in chosen:
        print("  %-26s ..." % task.name, end="", flush=True)
        r = attempt(task, key, args.model, args.gesta, args.verbose)
        results.append(r)
        mark = "solved" if r["solved"] else ("error" if r.get("error") else "unsolved")
        print(" %-9s %5d tokens  %6.1fs  %d turn(s)"
              % (mark, r.get("tokens", 0), r["seconds"], r["turns"]))

    solved = sum(1 for r in results if r["solved"])
    tokens = sum(r.get("tokens", 0) for r in results)
    seconds = sum(r["seconds"] for r in results)
    errors = [r for r in results if r.get("error")]

    print()
    print("model:   " + args.model)
    print("solved:  %d/%d" % (solved, len(results)))
    print(
        "tokens:  %d (prompt %d, completion %d)"
        % (
            tokens,
            sum(r.get("prompt_tokens", 0) for r in results),
            sum(r.get("completion_tokens", 0) for r in results),
        )
    )
    print("seconds: %.1f" % seconds)
    provider = [e for e in errors if e.get("error_kind") == "provider"]
    broken = [e for e in errors if e.get("error_kind") != "provider"]
    if provider:
        # Named apart from a wrong answer: the provider refused the request, so this run says
        # nothing about whether the model can do the task.
        print("provider refused %d of %d task(s); not counted as unsolved" % (len(provider), len(results)))
        for e in provider:
            print("  - %s: %s" % (e["task"], e["error"][:120]))
    if broken:
        print("errors:  %d" % len(broken))
        for e in broken:
            print("  - %s: %s" % (e["task"], e["error"][:140]))

    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            json.dump(
                {
                    "model": args.model,
                    "solved": solved,
                    "tasks": len(results),
                    "tokens": tokens,
                    "provider_refused": len(provider),
                    "results": results,
                },
                fh,
                indent=2,
            )
        print("\nwritten to " + args.out)
    return 0 if solved == len(results) else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
