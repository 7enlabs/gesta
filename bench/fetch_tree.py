#!/usr/bin/env python3
"""Sparse checkout over the read API: one subtree, its blobs, no history.

A clone hands over every changeset and every tree so one directory can be built. `fetch-tree` asks
the server for one subtree at one revision (`/v1/tree`), then asks for only the blobs named there
that are missing from `.gesta/cache/objects` (`/v1/object`). Nothing else is stored, so a CI job
pays for the files it writes.

The checks:

1. only the requested prefix lands in the destination;
2. the cache holds the file bytes and a second run moves nothing;
3. the destination has no store database, so no history was fetched.
"""

from __future__ import annotations

import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def run(args, cwd, expect=0):
    r = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, errors="replace")
    if expect is not None and r.returncode != expect:
        raise SystemExit(f"`gesta {' '.join(args)}` -> {r.returncode}\n{r.stdout}{r.stderr}")
    return r


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def main() -> int:
    served = tempfile.mkdtemp(prefix="tree-served-")
    client = tempfile.mkdtemp(prefix="tree-client-")
    server = None
    try:
        os.makedirs(os.path.join(served, "src"))
        os.makedirs(os.path.join(served, "docs"))
        open(os.path.join(served, "src", "a.txt"), "w").write("alpha\n")
        open(os.path.join(served, "src", "b.txt"), "w").write("beta\n")
        open(os.path.join(served, "docs", "c.txt"), "w").write("gamma\n")
        run(["init"], served)
        run(["commit", "-m", "three files"], served)

        port = free_port()
        server = subprocess.Popen(
            [GESTA, "serve", "--port", str(port)],
            cwd=served,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        for _ in range(100):
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/health", timeout=1):
                    break
            except Exception:
                time.sleep(0.1)
        else:
            print("FAIL: the server did not come up")
            return 1

        remote = f"http://127.0.0.1:{port}"
        first = run(
            ["fetch-tree", "main", "--path", "src", "--dest", client, "--remote", remote], served
        ).stdout.strip()
        if not os.path.exists(os.path.join(client, "src", "a.txt")):
            print(f"FAIL: src/a.txt was not checked out\n{first}")
            return 1
        if open(os.path.join(client, "src", "a.txt")).read() != "alpha\n":
            print("FAIL: src/a.txt has the wrong bytes")
            return 1
        if not os.path.exists(os.path.join(client, "src", "b.txt")):
            print("FAIL: src/b.txt was not checked out")
            return 1
        if os.path.exists(os.path.join(client, "docs", "c.txt")):
            print("FAIL: files outside the requested prefix were checked out")
            return 1
        if os.path.exists(os.path.join(client, ".gesta", "gesta.db")):
            print("FAIL: fetch-tree created a store database")
            return 1
        if "2 files checked out: 2 objects over the wire, 0 from the cache" not in first:
            print(f"FAIL: the first run did not report two wire objects\n{first}")
            return 1

        second = run(
            ["fetch-tree", "main", "--path", "src", "--dest", client, "--remote", remote], served
        ).stdout.strip()
        if "2 files checked out: 0 objects over the wire, 2 from the cache" not in second:
            print(f"FAIL: the second run did not answer from the cache\n{second}")
            return 1

        missing = run(
            ["fetch-tree", "no-such-branch", "--dest", client, "--remote", remote], client,
            expect=None,
        )
        if missing.returncode == 0:
            print("FAIL: an unknown revision was accepted")
            return 1

        print("PASS: one subtree checked out with no history, two blobs on the wire once, then cached")
        return 0
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        shutil.rmtree(served, ignore_errors=True)
        shutil.rmtree(client, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
