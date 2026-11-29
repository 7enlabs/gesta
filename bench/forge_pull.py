#!/usr/bin/env python3
"""Read from this tool's own HTTP server with `forge pull`, and check what arrived.

`forge_pull` is the read half of `forge push`. The pieces it is built from already existed and were
already tested - the bundle route, `Bundle::decode`, `apply_bundle`, the blame rebuild - so what this
checks is the join: that a second store can take a branch it has never seen, that pulling twice does
not duplicate, that a new changeset arrives with its author intact, and that the working tree and the
store end up agreeing.

Author preservation is the assertion worth having. `apply_bundle_opts(..., false)` keeps the local
branch and the merge decides the new head; getting that wrong is not a crash but a history where a
file's blame names the merge instead of the person who wrote it.
"""

import os
import re
import shutil
import socket
import subprocess
import sys
import time

_PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))
fails = []
checks = [0]


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def run(args, cwd, timeout=120):
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=timeout)


def check(name, ok, detail=""):
    checks[0] += 1
    print("  [%s] %s%s" % ("PASS" if ok else "FAIL", name, ("  " + detail) if detail and not ok else ""))
    if not ok:
        fails.append(name)


def changeset(out: str):
    m = re.search(r"\b(cs[0-9a-f]{6,})\b", out)
    return m.group(1) if m else None


def main() -> int:
    if not os.path.exists(GESTA):
        sys.exit("binary not found: " + GESTA)

    base = "/tmp/gesta_forge_pull"
    shutil.rmtree(base, ignore_errors=True)
    src = os.path.join(base, "src")
    dst = os.path.join(base, "dst")
    os.makedirs(src)
    os.makedirs(dst)

    run([GESTA, "init"], src)
    for name, body in (("a.txt", "one\n"), ("b.txt", "two\n")):
        with open(os.path.join(src, name), "w") as fh:
            fh.write(body)
    run([GESTA, "changeset", "create", "first", "--author", "alice"], src)
    first = changeset(run([GESTA, "log"], src).stdout)
    check("the source committed a changeset", first is not None, run([GESTA, "log"], src).stdout[-200:])
    run([GESTA, "changeset", "commit", first], src)

    tok_out = run([GESTA, "remote", "token", "add", "read", "reader"], src).stdout
    m = re.search(r"^[0-9a-f]{64}$", tok_out, re.M)
    check("the source issued a read token", m is not None, tok_out[-200:])
    token = m.group(0) if m else ""

    port = free_port()
    server = subprocess.Popen(
        [GESTA, "serve", "--port", str(port)],
        cwd=src,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        # Poll the port instead of sleeping a fixed time: a fixed sleep is either slower than needed
        # on every run or too short on a loaded machine, and the failure then looks like a defect.
        ready = False
        for _ in range(100):
            s = socket.socket()
            if s.connect_ex(("127.0.0.1", port)) == 0:
                s.close()
                ready = True
                break
            s.close()
            time.sleep(0.1)
        check("the source started serving", ready)

        run([GESTA, "init"], dst)
        url = "http://127.0.0.1:%d" % port
        r = run([GESTA, "forge", "pull", url, "main", "--token", token, "--remote", "origin",
                 "--author", "forge"], dst)
        check("forge pull succeeded", r.returncode == 0, (r.stdout + r.stderr)[-400:])
        check(
            "it reported one changeset applied",
            "pulled 1 changeset" in r.stdout,
            r.stdout[-300:],
        )
        check(
            "both files arrived on disk",
            os.path.exists(os.path.join(dst, "a.txt")) and os.path.exists(os.path.join(dst, "b.txt")),
            str(sorted(os.listdir(dst))),
        )

        blame = run([GESTA, "blame", "a.txt"], dst).stdout
        check(
            "blame names the author who wrote the line, not the merge",
            "alice" in blame and "forge" not in blame,
            blame[-300:],
        )

        st = run([GESTA, "status"], dst).stdout
        check("the pulled tree is clean", "working tree clean" in st, st[-300:])
        fsck = run([GESTA, "fsck"], dst).stdout
        check("the store is consistent after a pull", "consistent" in fsck, fsck[-300:])

        again = run([GESTA, "forge", "pull", url, "main", "--token", token, "--remote", "origin",
                     "--author", "forge"], dst)
        check(
            "pulling twice applies nothing the second time",
            "pulled 0 changeset" in again.stdout,
            again.stdout[-300:],
        )

        with open(os.path.join(src, "c.txt"), "w") as fh:
            fh.write("three\n")
        run([GESTA, "changeset", "create", "second", "--author", "bob"], src)
        second = changeset(run([GESTA, "log"], src).stdout)
        run([GESTA, "changeset", "commit", second], src)
        third = run([GESTA, "forge", "pull", url, "main", "--token", token, "--remote", "origin",
                     "--author", "forge"], dst)
        check(
            "a later commit on the source arrives on the next pull",
            "pulled 1 changeset" in third.stdout,
            third.stdout[-300:],
        )
        blame_c = run([GESTA, "blame", "c.txt"], dst).stdout
        check(
            "the new file's blame names its author",
            "bob" in blame_c,
            blame_c[-300:],
        )
    finally:
        server.terminate()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
        shutil.rmtree(base, ignore_errors=True)

    # Counted, not written down. The first version printed a hardcoded total and reported "10/10"
    # beside twelve PASS lines, which is the kind of number a reader trusts without checking.
    total = checks[0]
    passed = total - len(fails)
    print()
    print("%d/%d forge pull checks pass" % (passed, total))
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main())
