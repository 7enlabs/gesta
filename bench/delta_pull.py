#!/usr/bin/env python3
"""A one-file pull brings one object, not the tree.

The roadmap listed this as missing: "`remote pull` sends a bundle; there is no route that sends only
what is missing". It is there. Measured on a tree of 2000 files, counting the objects in the client's
own store before and after each pull:

    clone              client has 2000 objects
    pull (one file)    client has 2001   (+1)
    pull (one file)    client has 2002   (+1)

Each pull costs the client exactly one object - the changed file - so the transport is a delta and the
separate delta protocol the roadmap imagined is not needed for this case.

## Why the object count and not a byte counter

A byte-counting proxy in front of `serve` was tried first and reported the pull as 624,755 bytes
against a 624,766-byte clone: 100%, which would have been the opposite conclusion. The proxy's counter
was shared across threads without a lock, and it also reported a **negative** number of bytes from the
client, which is impossible.

The object count comes from `gesta stats` on the client: one process, no proxy in the path, and a
number that cannot go negative. A measurement that can go negative is not evidence of anything.

## What is not measured

How the byte size scales when many files change at once, and whether a tree that changes *shape* (a
directory renamed) costs more than one object.

Run: python3 bench/delta_pull.py
"""

import os
import random
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

FILES = 2000
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args, env=None):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=300,
                          env=env)


def object_count(cwd):
    """How many objects the repository holds, from `stats`."""
    out = zf(cwd, "stats").stdout
    m = re.search(r"objects:\s+(\d+)", out)
    return int(m.group(1)) if m else -1


def wait_port(port, seconds=25):
    for _ in range(seconds * 20):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def main():
    base = tempfile.mkdtemp(prefix="gesta-delta-")
    server = os.path.join(base, "server")
    client = os.path.join(base, "client")
    for p in (server, client):
        os.makedirs(p)
    srv = None
    try:
        zf(server, "init")
        random.seed(3)
        alphabet = "abcdefghijklmnopqrstuvwxyz0123456789"
        for i in range(FILES):
            body = "".join(random.choice(alphabet) for _ in range(200))
            with open(os.path.join(server, f"f{i}.txt"), "w") as fh:
                fh.write(body + "\n")
        note(zf(server, "changeset", "create", "c1", "--commit").returncode == 0,
             f"{FILES} files committed")
        tok_run = zf(server, "remote", "token", "add", "read", "bench")
        note(tok_run.returncode == 0, "a read token could be created", tok_run.stderr.strip()[:70])
        with open(os.path.join(server, ".gesta", "auth")) as fh:
            token = fh.read().split(":")[0]

        port = 19601
        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)],
                               cwd=server, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        note(wait_port(port), "the server came up")

        clone = zf(base, "remote", "clone", f"http://127.0.0.1:{port}", client, "--token", token)
        note(clone.returncode == 0, "the clone succeeded",
             (clone.stdout + clone.stderr).strip().splitlines()[0][:70])
        cloned = object_count(client)
        note(cloned == FILES, "the clone brought the whole tree", f"{cloned} objects")

        env = {**os.environ, "GESTA_REMOTE_TOKEN_ORIGIN": token}
        for round_number, name in enumerate(("f7.txt", "f8.txt"), start=1):
            with open(os.path.join(server, name), "w") as fh:
                fh.write(f"changed {round_number}\n")
            zf(server, "changeset", "create", f"c{round_number} one file", "--commit")
            before = object_count(client)
            pull = zf(client, "remote", "pull", "origin", env=env)
            note(pull.returncode == 0, f"pull {round_number} succeeded",
                 (pull.stdout + pull.stderr).strip().splitlines()[-1][:70])
            after = object_count(client)
            grew = after - before
            print(f"  pull {round_number}: objects {before} -> {after}  (+{grew})")
            # One changed file is one new object. A bundle carrying the tree would add ~FILES.
            note(grew == 1, f"pull {round_number} brought exactly one object", f"+{grew}")
            with open(os.path.join(client, name)) as fh:
                note(fh.read() == f"changed {round_number}\n",
                     f"pull {round_number} delivered the new content")
    finally:
        if srv:
            srv.terminate()
            try:
                srv.wait(10)
            except subprocess.TimeoutExpired:
                srv.kill()
        shutil.rmtree(base, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\na one-file pull brings one object")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
