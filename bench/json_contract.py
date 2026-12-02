#!/usr/bin/env python3
"""The `--json` surface is a contract, and nothing was checking it.

Every document carries `"schema": "gesta@1"`. That string tells a caller the shape will not move
underneath them, and until now nothing enforced it: a field could be renamed, or dropped, and the only
warning would be a script breaking in someone else's repository.

This runs a set of commands with `--json` against a fixture repository, records the top-level keys of
each document, and compares against `bench/json-contract.json`. A key that disappears or changes name
fails the check, which means removing one is a decision made on purpose - a new schema number, or a
fix to the contract file in the same commit - rather than an accident.

    python3 bench/json_contract.py            # check
    python3 bench/json_contract.py --update   # rewrite the contract after a deliberate change

Nested shapes are recorded one level deep for the objects inside the first array, because that is where
a rename usually lands (`files[].path` -> `files[].name`) and a top-level comparison would miss it.

Run: python3 bench/json_contract.py
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))
CONTRACT = os.path.join(ROOT, "bench", "json-contract.json")

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def run(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=180)


def shape_of(doc):
    """Top-level keys, plus the keys of the objects in the first array of each of them."""
    if isinstance(doc, list):
        out = {"<array>": {}}
        for item in doc[:1]:
            if isinstance(item, dict):
                out["<array>"] = sorted(item.keys())
        return out
    if not isinstance(doc, dict):
        return {}
    out = {}
    for key, value in doc.items():
        if isinstance(value, list) and value and isinstance(value[0], dict):
            out[key] = sorted(value[0].keys())
        else:
            out[key] = None
    return out


def fixture(d):
    """A repository with enough state that every command has something to say."""
    run(d, "init")
    os.makedirs(os.path.join(d, "sub"), exist_ok=True)
    for name, body in (("a.txt", "one\n"), ("sub/b.txt", "two\n")):
        with open(os.path.join(d, name), "w") as fh:
            fh.write(body)
    run(d, "changeset", "create", "first change", "--commit")
    run(d, "tag", "v1.0")
    with open(os.path.join(d, "a.txt"), "w") as fh:
        fh.write("one changed\n")
    run(d, "changeset", "create", "second change", "--commit")
    # A remote, so `remote list` has a row to shape: an empty array documents nothing.
    run(d, "remote", "add", "origin", "https://example.invalid/repo")
    run(d, "branch", "create", "side")
    with open(os.path.join(d, "a.txt"), "w") as fh:
        fh.write("pending edit\n")
    run(d, "changeset", "create", "a pending one")


def collect(d):
    """Every command with a JSON form, and the shape it answers with."""
    shapes = {}
    commands = {
        "status": ["status", "--json"],
        "brief": ["brief", "--json"],
        "log": ["log", "--json"],
        "ls": ["ls", "--json"],
        "describe": ["describe", "--json"],
        "changeset_list": ["changeset", "list", "--json"],
        "changeset_diff": ["changeset", "diff", "HEAD~1", "--json"],
        "branch_list": ["branch", "list", "--json"],
        "tag_list": ["tag", "--list", "--json"],
        "remote_list": ["remote", "list", "--json"],
        "name_rev": ["name-rev", "--json"],
        "stats": ["stats", "--json"],
        "show": ["show", "a.txt", "--json"],
    }
    for name, args in commands.items():
        r = run(d, *args)
        if r.returncode != 0 and not r.stdout.strip():
            shapes[name] = {"error": sorted(["schema", "error"])}
            continue
        try:
            shapes[name] = shape_of(json.loads(r.stdout))
        except json.JSONDecodeError:
            shapes[name] = {"<not json>": None}
    return shapes


def main():
    update = "--update" in sys.argv
    d = tempfile.mkdtemp(prefix="gesta-json-")
    try:
        fixture(d)
        shapes = collect(d)
    finally:
        shutil.rmtree(d, ignore_errors=True)

    if update:
        with open(CONTRACT, "w") as fh:
            json.dump(shapes, fh, indent=2, sort_keys=True)
            fh.write("\n")
        print(f"wrote {CONTRACT} with {len(shapes)} documents")
        return 0

    if not os.path.exists(CONTRACT):
        note(False, "the contract file exists", CONTRACT)
        return 1
    with open(CONTRACT) as fh:
        want = json.load(fh)

    note(set(shapes) == set(want), "every command in the contract still answers",
         f"missing {sorted(set(want) - set(shapes))}, new {sorted(set(shapes) - set(want))}")

    for name in sorted(set(shapes) & set(want)):
        got, expected = shapes[name], want[name]
        if got != expected:
            gone = sorted(set(expected) - set(got))
            added = sorted(set(got) - set(expected))
            changed = sorted(k for k in set(got) & set(expected) if got[k] != expected[k])
            note(False, f"{name} keeps its documented shape",
                 f"removed {gone}, added {added}, changed {changed}")
        else:
            print(f"  [ok] {name} keeps its documented shape")

    print(f"\n{len(failures)} failed" if failures
          else f"\n{len(shapes)} JSON documents keep the shape `gesta@1` promises")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
