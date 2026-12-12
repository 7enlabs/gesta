#!/usr/bin/env python3
"""Checkpoints: the tree an agent returns to after its own process dies.

Two claims are driven here, both over a real stdio MCP process:

- a write tool records the tree before it touches it, so the session that dies
  mid-run leaves something to come back to;
- a checkpoint restores the files and leaves the branch head and the history alone.

Run: python3 bench/mcp_checkpoint.py
"""

import json
import os
import shutil
import signal
import subprocess
import sys
import time

from _root import bench_root

_HERE = os.path.dirname(os.path.abspath(__file__))
_PROJECT = os.path.dirname(_HERE)
ZF = os.environ.get("ZF_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))
ROOT = bench_root("zf_checkpoint")
results = []


def record(name, ok, detail=""):
    results.append((name, ok, detail))
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}")
    if not ok and detail:
        for line in str(detail).split("\n")[:6]:
            print(f"         {line}")


def run(*args, cwd=None, env=None):
    r = subprocess.run([ZF, *args], capture_output=True, text=True, cwd=cwd, env=env)
    return r.returncode, (r.stdout + r.stderr).strip()


def write(d, path, text):
    full = os.path.join(d, path)
    os.makedirs(os.path.dirname(full) or d, exist_ok=True)
    with open(full, "w") as fh:
        fh.write(text)


def read(d, path):
    try:
        with open(os.path.join(d, path)) as fh:
            return fh.read()
    except FileNotFoundError:
        return None


def mcp_session(cwd, messages, env=None):
    proc = subprocess.Popen(
        [ZF, "mcp"],
        cwd=cwd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    payload = "\n".join(json.dumps(m) for m in messages) + "\n"
    out, err = proc.communicate(payload, timeout=60)
    responses = []
    for line in out.splitlines():
        line = line.strip()
        if line:
            try:
                responses.append(json.loads(line))
            except json.JSONDecodeError:
                pass
    return responses, err


def call(cwd, tool, args=None, env=None, rid=2):
    messages = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {
            "jsonrpc": "2.0",
            "id": rid,
            "method": "tools/call",
            "params": {"name": tool, "arguments": args or {}},
        },
    ]
    responses, _ = mcp_session(cwd, messages, env=env)
    for r in responses:
        if r.get("id") == rid:
            return r
    return {}


def payload(resp):
    """The JSON body a tool returned, whether it came in `content` text or structuredContent."""
    body = resp.get("result", {}).get("structuredContent")
    if body:
        return body
    for part in resp.get("result", {}).get("content", []) or []:
        if part.get("type") == "text":
            try:
                return json.loads(part["text"])
            except json.JSONDecodeError:
                return {"text": part["text"]}
    return {}


def main():
    subprocess.run(["rm", "-rf", ROOT], check=True)
    os.makedirs(ROOT)
    rc, out = run("init", cwd=ROOT)
    record("gesta init", rc == 0, out)
    write(ROOT, "a.txt", "v1\n")
    write(ROOT, "keep.txt", "k1\n")
    rc, out = run("commit", "-m", "base", cwd=ROOT)
    record("base commit", rc == 0 and "committed" in out, out)

    responses, _ = mcp_session(
        ROOT,
        [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
        ],
    )
    tools = []
    for r in responses:
        if r.get("id") == 2:
            tools = [t["name"] for t in r.get("result", {}).get("tools", [])]
    record("checkpoint tools are listed", "gesta_checkpoint" in tools, str(tools)[:400])
    record(
        "restore is listed",
        "gesta_checkpoint_restore" in tools and "gesta_checkpoint_list" in tools,
        str(tools)[:400],
    )
    record(
        "the checkpoint list tool is marked read-only",
        any(
            t.get("name") == "gesta_checkpoint_list"
            and t.get("annotations", {}).get("readOnlyHint") is True
            for r in responses
            if r.get("id") == 2
            for t in r.get("result", {}).get("tools", [])
        ),
        "",
    )

    # The tree moves, then the write tool runs and is supposed to have recorded it first.
    write(ROOT, "a.txt", "v1\nv2\n")
    body = payload(call(ROOT, "gesta_checkpoint", {"note": "before the rewrite"}))
    cp = body.get("checkpoint") or {}
    record("a checkpoint was recorded", cp.get("id") == 1, json.dumps(body)[:300])
    record("it counts the changed file", cp.get("files") == 1, json.dumps(body)[:300])

    body = payload(call(ROOT, "gesta_checkpoint", {"note": "nothing moved"}))
    record(
        "the same tree is not recorded twice",
        body.get("checkpoint") is None,
        json.dumps(body)[:300],
    )

    # A second record over the same path with different content is a different state: this was the
    # bug, and a checkpoint that drops it is a checkpoint that loses exactly the edit worth keeping.
    write(ROOT, "a.txt", "v1\nv2\nv3\n")
    body = payload(call(ROOT, "gesta_checkpoint", {"note": "later"}))
    record(
        "a content change over the same paths is recorded",
        (body.get("checkpoint") or {}).get("id") == 2,
        json.dumps(body)[:300],
    )

    # The write tool path: gesta_commit is a write tool, so the tree is recorded before it runs -
    # whether or not the tool then succeeds. A checkpoint that only exists after a successful write
    # is a checkpoint that is missing exactly when the write is what killed the process.
    write(ROOT, "a.txt", "v1\nv2\nv3\nv4\n")
    resp = call(ROOT, "gesta_commit", {"id": "csnotthere"})
    record(
        "gesta_commit with a bad id reports the error",
        resp.get("error") is not None or resp.get("result", {}).get("isError") is True,
        json.dumps(resp)[:300],
    )
    rc, out = run("checkpoint", "list", cwd=ROOT)
    record(
        "the write tool recorded the tree before it ran",
        "before gesta_commit" in out,
        out,
    )

    # The crash: a process edits and is killed outright, then a fresh process comes back.
    before_head = run("status", cwd=ROOT)[1]
    marker = run("checkpoint", "list", "--json", cwd=ROOT)[1]
    last = max((c["id"] for c in json.loads(marker).get("checkpoints", [])), default=0)
    record("there is a checkpoint to return to", last >= 1, marker[:300])

    expected = read(ROOT, "a.txt")
    child = subprocess.Popen(
        [
            "sh",
            "-c",
            f"printf 'v9\\n' > {ROOT}/a.txt && rm -f {ROOT}/keep.txt && sleep 30",
        ]
    )
    time.sleep(0.6)
    os.kill(child.pid, signal.SIGKILL)
    child.wait()
    record("the killed process left the tree dirty", read(ROOT, "keep.txt") is None, "")

    body = payload(call(ROOT, "gesta_checkpoint_restore", {"id": last}))
    record(
        "restore reports what it wrote",
        (body.get("files") or 0) >= 1,
        json.dumps(body)[:300],
    )
    record(
        "restore put the file back",
        read(ROOT, "a.txt") == expected,
        f"{read(ROOT, 'a.txt')!r} != {expected!r}",
    )
    record(
        "restore put the deleted file back",
        read(ROOT, "keep.txt") == "k1\n",
        repr(read(ROOT, "keep.txt")),
    )
    after_head = run("status", cwd=ROOT)[1]
    head_before = [ln for ln in before_head.splitlines() if ln.startswith("HEAD:")]
    head_after = [ln for ln in after_head.splitlines() if ln.startswith("HEAD:")]
    record("restore left the head where it was", head_before == head_after, f"{head_before} vs {head_after}")

    rc, err = run("checkpoint", "restore", "999", cwd=ROOT)
    record(
        "restoring an id that is not there is an error, not a silence",
        rc != 0 and "no checkpoint 999" in err,
        err,
    )

    passed = sum(1 for _, ok, _ in results if ok)
    print(f"{passed}/{len(results)} checkpoint checks pass")
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
