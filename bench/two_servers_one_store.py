#!/usr/bin/env python3
"""Two servers, one store: do writes that land through both survive?

SQLite with WAL and a busy timeout should let two processes write the same file. Whether it does -
and whether a writer that gets 200 is actually in the store - is what this checks.

Measured on this box, 24 writers on **one branch** through two servers:

    responses     {200: 24}, 85 ms wall, median 13 ms, max 83 ms
    changesets    24 recorded, `brief` showed 24 pending
    commit        24/24 committed by id
    the tree      25 files on main (1 base + 24), 0 missing
    fsck          consistent, 25 objects

So both servers wrote the same branch concurrently and nothing was lost.

## The trap this bench exists to avoid

`ls` shows the **committed head**, not pending changesets. Read the tree right after the writes and it
reports 1 file, which looks exactly like 24 lost writes:

    files on main: 1 (expected 1 + up to 24)
    acked 200 but MISSING from the tree: 24

Nothing was lost - they were pending. That is `gesta`'s model (`changeset` is pending until
committed), and a check written against `ls` alone would have reported a data-loss bug that was not
there. This bench commits each changeset by id and then reads the tree, because that is the only point
at which the tree is the answer.

Run: python3 bench/two_servers_one_store.py
"""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

WRITERS = 24
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=180)


def wait_port(port, seconds=25):
    for _ in range(seconds * 20):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def post(port, token, body, timeout=120):
    try:
        s = socket.create_connection(("127.0.0.1", port), 30)
        s.sendall(
            f"POST /v1/changeset HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n"
            f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body
        )
        s.settimeout(timeout)
        data = b""
        while True:
            c = s.recv(65536)
            if not c:
                break
            data += c
            if b"\r\n\r\n" in data:
                head, _, rest = data.partition(b"\r\n\r\n")
                m = re.search(rb"Content-Length: (\d+)", head, re.I)
                if m and len(rest) >= int(m.group(1)):
                    break
        s.close()
        head, _, body_out = data.partition(b"\r\n\r\n")
        return int(head.split()[1]), body_out
    except OSError as e:
        return -1, str(e).encode()


def main():
    d = tempfile.mkdtemp(prefix="gesta-two-servers-")
    servers = []
    try:
        zf(d, "init")
        with open(os.path.join(d, "base.txt"), "w") as fh:
            fh.write("base\n")
        zf(d, "changeset", "create", "c0", "--commit")
        tok_run = zf(d, "remote", "token", "add", "write", "bench")
        note(tok_run.returncode == 0, "a write token could be created", tok_run.stderr.strip()[:70])
        with open(os.path.join(d, ".gesta", "auth")) as fh:
            token = fh.read().split(":")[0]

        ports = [19201, 19202]
        for port in ports:
            servers.append(subprocess.Popen(
                [ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)], cwd=d,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        note(all(wait_port(p) for p in ports), "two servers came up on one store")

        out = []

        def writer(i):
            port = ports[i % len(ports)]
            payload = json.dumps({
                "message": f"two servers, writer {i}",
                "branch": "main",
                "files": [{"path": f"s{i}.txt", "content": f"{i}\n"}],
            }).encode()
            code, body = post(port, token, payload)
            out.append((i, port, code, body[:60]))

        threads = [threading.Thread(target=writer, args=(i,)) for i in range(WRITERS)]
        started = time.perf_counter()
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        wall = (time.perf_counter() - started) * 1000

        codes = {}
        for _, _, code, _ in out:
            codes[code] = codes.get(code, 0) + 1
        note(codes == {200: WRITERS}, f"{WRITERS} writers on one branch through two servers",
             f"{codes} in {wall:.0f} ms")
        if codes != {200: WRITERS}:
            for i, port, code, body in out:
                if code != 200:
                    note(False, "a write through a second server", f"writer {i} port {port}: "
                         f"{body!r}")
                    break

        # The tree only shows committed changesets, so commit each one before reading it.
        listing = zf(d, "changeset", "list")
        ids = re.findall(r"cs[0-9a-f]{12}", listing.stdout)
        note(len(ids) == WRITERS, "every write became a changeset", f"{len(ids)} recorded")
        committed = 0
        for cs in ids:
            if zf(d, "changeset", "commit", cs).returncode == 0:
                committed += 1
        note(committed == WRITERS, "every changeset commits", f"{committed}/{len(ids)}")

        tree = zf(d, "ls")
        listed = [l.strip() for l in tree.stdout.splitlines() if l.strip().endswith(".txt")]
        missing = [i for i in range(WRITERS) if f"s{i}.txt" not in listed]
        note(not missing, "every acknowledged write is in the tree",
             f"{len(listed)} files, missing {missing[:6]}")

        fsck = zf(d, "fsck", "--verify")
        note(fsck.returncode == 0, "the store is consistent",
             fsck.stdout.strip().splitlines()[0][:60] if fsck.stdout.strip() else "")
    finally:
        for s in servers:
            s.terminate()
            try:
                s.wait(10)
            except subprocess.TimeoutExpired:
                s.kill()
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\ntwo servers wrote one store without loss")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
