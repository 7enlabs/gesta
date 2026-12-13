#!/usr/bin/env python3
"""Two machines, one branch: a stale push must be refused, not applied.

Two people clone, both work, both push. The second push is stale - it was built on a head the remote
no longer has. The only safe answers are to refuse it or to merge it; silently overwriting is data
loss, and it is the failure this checks for.

Measured, two clones of `http://127.0.0.1:<port>`:

    A pushes                          rc 0   "pushed 1 changeset(s), 1 object(s) of main"
    B pushes, stale                   rc 2   409 "remote branch main is at cs50a72a0748c4 which
                                              the push does not contain; pull first"
    the remote afterwards             a.txt and base.txt, A's work intact
    fsck                              consistent

So the refusal is real, it names the head the push is missing, it says what to do, and it is a 409
rather than a 500 - a conflict is the caller's state to resolve, not a server fault.

## What this bench also cost to learn

Three attempts produced 401 and 2 before the first real measurement, and none of them was a defect:

- `remote push` takes no `--token`; the token lives with the remote or in the environment.
- `remote add --token` **refuses without a secret store** (rc 2) rather than writing a credential into
  the store that `backup` copies. The warning says so. Reading only the tail of the output made it
  look like it had succeeded.
- the variable is `GESTA_REMOTE_TOKEN_<NAME>`, not `GESTA_REMOTE_TOKEN`. `origin` means
  `GESTA_REMOTE_TOKEN_ORIGIN`.

Run: python3 bench/stale_push.py
"""

import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args, env=None):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=180,
                          env=env)


def wait_port(port, seconds=25):
    for _ in range(seconds * 20):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def main():
    base = tempfile.mkdtemp(prefix="gesta-stale-")
    server = os.path.join(base, "server")
    a = os.path.join(base, "a")
    b = os.path.join(base, "b")
    for p in (server, a, b):
        os.makedirs(p)
    srv = None
    try:
        zf(server, "init")
        with open(os.path.join(server, "base.txt"), "w") as fh:
            fh.write("base\n")
        zf(server, "changeset", "create", "c0", "--commit")
        tok_run = zf(server, "remote", "token", "add", "write", "bench")
        note(tok_run.returncode == 0, "a write token could be created", tok_run.stderr.strip()[:70])
        with open(os.path.join(server, ".gesta", "auth")) as fh:
            token = fh.read().split(":")[0]

        port = 19301
        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)], cwd=server,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        note(wait_port(port), "the server came up")
        url = f"http://127.0.0.1:{port}"

        for name, path in (("a", a), ("b", b)):
            r = zf(base, "remote", "clone", url, path, "--token", token)
            note(r.returncode == 0, f"clone {name} succeeded", r.stderr.strip()[:70])

        # `remote push` reads its credential from the environment, named after the remote.
        env = {**os.environ, "GESTA_REMOTE_TOKEN_ORIGIN": token}

        def work(path, name):
            with open(os.path.join(path, f"{name}.txt"), "w") as fh:
                fh.write(f"from {name}\n")
            zf(path, "changeset", "create", f"work by {name}", "--commit")
            r = zf(path, "remote", "push", "origin", env=env)
            return r

        first = work(a, "a")
        note(first.returncode == 0, "the first push succeeds",
             ((first.stdout + first.stderr).strip().splitlines() or [""])[-1][:80])

        stale = work(b, "b")
        out = (stale.stdout + stale.stderr).strip()
        # 6, not 2: the command and the arguments are right, and the same one succeeds after a pull.
        # 2 would tell a script to fix its own call, and 500 would tell it to try again later.
        note(stale.returncode == 6, "a stale push is refused with exit 6",
             out.splitlines()[-1][:80] if out else "")
        note("pull first" in out, "the refusal says what to do", out[:100])

        tree = zf(server, "ls")
        files = [l.strip() for l in tree.stdout.splitlines() if l.strip().endswith(".txt")]
        note("a.txt" in files and "base.txt" in files,
             "the stale push did not overwrite the remote", str(files))
        fsck = zf(server, "fsck", "--verify")
        note(fsck.returncode == 0, "the store is consistent", fsck.stdout.strip()[:50])
    finally:
        if srv:
            srv.terminate()
            try:
                srv.wait(10)
            except subprocess.TimeoutExpired:
                srv.kill()
        shutil.rmtree(base, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\na stale push is refused and loses nothing")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
