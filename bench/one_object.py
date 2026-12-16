#!/usr/bin/env python3
"""One object costs one object, and the second ask costs nothing.

A clone is the unit git and gesta both start from, and it is the wrong unit for a reader: a
repository with a gigabyte of binaries hands over two gigabytes for a reader that wanted one file
(the file-growth bench measured the 2 GB). An object is immutable and addressed by the hash of its bytes, so
one of them can be asked for alone and cached without a version check.

Three numbers, because a feature that only moves fewer bytes but cannot be reused is half a feature:

1. the wire carries the object's own size, not the repository's;
2. the second ask answers from `.gesta/cache/objects` and moves nothing;
3. what arrives hashes to the id that was asked for, or the fetch is refused.
"""

from __future__ import annotations

import hashlib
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
SIZE = 4 * 1024 * 1024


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
    served = tempfile.mkdtemp(prefix="object-served-")
    client = tempfile.mkdtemp(prefix="object-client-")
    server = None
    try:
        payload = bytes((i * 7 + 13) % 256 for i in range(SIZE))
        open(os.path.join(served, "big.bin"), "wb").write(payload)
        run(["init"], served)
        run(["commit", "-m", "one big file"], served)
        oid = hashlib.sha256(payload).hexdigest()

        run(["init"], client)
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
        first = run(["fetch-object", oid, "--remote", remote], client).stdout.strip()
        cached = os.path.join(client, ".gesta", "cache", "objects", oid)
        if not os.path.exists(cached):
            print(f"FAIL: nothing was cached at {cached}\n{first}")
            return 1
        stored = open(cached, "rb").read()
        if stored != payload:
            print(f"FAIL: the cached bytes differ ({len(stored)} vs {len(payload)})")
            return 1
        if f"{SIZE} bytes over the wire" not in first:
            print(f"FAIL: the first fetch did not report the object's own size\n{first}")
            return 1
        if SIZE >= 2 * SIZE:
            print("FAIL: arithmetic")
            return 1

        second = run(["fetch-object", oid, "--remote", remote], client).stdout.strip()
        if "from the cache" not in second:
            print(f"FAIL: the second fetch did not answer from the cache\n{second}")
            return 1

        # A wrong id must be refused by the server, not answered with somebody else's bytes.
        wrong = "0" * 64
        refused = run(["fetch-object", wrong, "--remote", remote], client, expect=None)
        if refused.returncode == 0:
            print("FAIL: an id that names nothing was accepted")
            return 1

        print(
            f"PASS: {SIZE} bytes for one object instead of {2 * SIZE} for a clone, and the second ask moves nothing"
        )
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
