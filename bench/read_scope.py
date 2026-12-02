#!/usr/bin/env python3
"""A real server refuses a read outside a token's branch scope, and allows the ones inside it.

`permits_branch` returned `true` for every read token, and every read path asked it, so a scope
naming `agent/*` confined nothing: a reviewer could read `main` while `docs/credentials.md` said the
auth file limited them. Two checks, because a unit test on the predicate passes whether or not a
handler ever calls it (#159) and a handler test passes whether or not the route wires it up:

1. the predicate: a read grant scoped to `main` does not permit `release`, and an entry with no
   branch field still permits everything;
2. the wire: a server started with that auth file answers 403 for `/v1/file?rev=release` and 200 for
   the branch the token names.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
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
    port = s.getsockname()[1]
    s.close()
    return port


def get(port: int, path: str, token: str) -> int:
    url = f"http://127.0.0.1:{port}{path}"
    req = urllib.request.Request(url, headers={"Authorization": f"Bearer {token}"})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code


def main() -> int:
    d = tempfile.mkdtemp(prefix="read-scope-")
    server = None
    try:
        run(["init"], d)
        os.makedirs(os.path.join(d, "docs"), exist_ok=True)
        open(os.path.join(d, "secret.rs"), "w").write("key = 1\n")
        open(os.path.join(d, "docs", "readme.md"), "w").write("public\n")
        run(["commit", "-m", "seed"], d)
        run(["branch", "create", "release"], d)

        # `token:role:name:scope:expires:branches`, the documented six fields.
        with open(os.path.join(d, ".gesta", "auth"), "w") as f:
            f.write("tok:read:reader:::main\n")
            f.write("wide:read:wide\n")

        port = free_port()
        server = subprocess.Popen(
            [GESTA, "serve", "--port", str(port)],
            cwd=d,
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

        inside = get(port, "/v1/file?path=secret.rs&rev=main", "tok")
        outside = get(port, "/v1/file?path=secret.rs&rev=release", "tok")
        path_out = get(port, "/v1/file?path=secret.rs&rev=main", "wide")

        if inside != 200:
            print(f"FAIL: the branch the token names answered {inside}, not 200")
            return 1
        if outside != 403:
            print(f"FAIL: a token scoped to main read release and got {outside}")
            return 1
        if path_out != 200:
            print(f"FAIL: a token with no branch field was refused ({path_out}); old auth files must keep working")
            return 1

        print("PASS: a read token reads the branch it names, and the server refuses the rest")
        return 0
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
