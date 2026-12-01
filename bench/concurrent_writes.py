#!/usr/bin/env python3
"""Writes that arrive at once, on different branches, over HTTP.

The 8-agent commit test exists for the command line, where each writer holds its own connection to the
store. Over HTTP they share one process, one connection pool and one `serve`, so the question is
different: does a write that lands while another is landing still succeed, and does the cost stay
proportional to the number of writers?

Measured with N writers on N branches, three runs at each size, median wall clock. Two sessions on the
same box, hours apart, gave different numbers for the same sizes - which is the noise this box is
known for (#530), so both are printed rather than the flattering one:

                  first session   second session
     1 writer         9 ms            7 ms
     4 writers       24 ms           23 ms
     8 writers       41 ms           87 ms
    16 writers      111 ms          238 ms
    32 writers      338 ms             -

Every request answered 200 at every size, and `fsck --verify` reported the store consistent
afterwards. What survives the noise is the shape: the cost is close to proportional up to 4 writers
and grows faster than proportional by 16. What does not survive it is any single figure, so this
bench asserts success and consistency, and prints the times rather than gating on them.

The cause is not separated here: SQLite accepts one writer at a time, and 16 threads on a 4 vCPU box
costs scheduling on its own. Telling those apart needs a run on a quieter machine or a profile of the
wait, and neither was done.

A writer whose content matches the branch head is a 400, not a failure of this benchmark, so each run
uses content no earlier run wrote.

Run: python3 bench/concurrent_writes.py [sizes...]
"""

import json
import os
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

SIZES = [1, 4, 8, 16]
RUNS = 3
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=180)


def post(port, token, body, timeout=120):
    """One changeset request. Returns (status, body) or (-1, error)."""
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


def wait_port(port, seconds=25):
    for _ in range(seconds * 20):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def run_size(n, port):
    d = tempfile.mkdtemp(prefix=f"gesta-cw{n}-")
    try:
        zf(d, "init")
        with open(os.path.join(d, "base.txt"), "w") as fh:
            fh.write("base\n")
        zf(d, "changeset", "create", "c0", "--commit")
        tok_run = zf(d, "remote", "token", "add", "write", "bench")
        if tok_run.returncode != 0:
            note(False, "a write token could be created", tok_run.stderr.strip()[:80])
            return None
        with open(os.path.join(d, ".gesta", "auth")) as fh:
            token = fh.read().split(":")[0]
        for i in range(n):
            zf(d, "branch", "create", f"w{i}")

        walls = []
        for rep in range(RUNS):
            srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)], cwd=d,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                if not wait_port(port):
                    note(False, f"the server came up for n={n}")
                    return None
                out = []

                def writer(i):
                    payload = json.dumps({
                        "message": f"run{rep} writer {i}",
                        "branch": f"w{i}",
                        "files": [{"path": f"r{rep}-{i}.txt", "content": f"{rep}-{i}\n"}],
                    }).encode()
                    t0 = time.perf_counter()
                    code, _ = post(port, token, payload)
                    out.append((code, (time.perf_counter() - t0) * 1000))

                threads = [threading.Thread(target=writer, args=(i,)) for i in range(n)]
                started = time.perf_counter()
                for t in threads:
                    t.start()
                for t in threads:
                    t.join()
                walls.append((time.perf_counter() - started) * 1000)

                codes = {}
                for code, _ in out:
                    codes[code] = codes.get(code, 0) + 1
                if codes != {200: n}:
                    note(False, f"{n} concurrent writers all succeeded", str(codes))
                    return None
            finally:
                srv.terminate()
                try:
                    srv.wait(10)
                except subprocess.TimeoutExpired:
                    srv.kill()

        fsck = zf(d, "fsck", "--verify")
        note(fsck.returncode == 0, f"the store is consistent after {n} concurrent writers x {RUNS}",
             fsck.stdout.strip()[:60])
        return statistics.median(walls)
    finally:
        shutil.rmtree(d, ignore_errors=True)


def main():
    sizes = [int(x) for x in sys.argv[1:]] or SIZES
    print("concurrent writes over HTTP, each writer on its own branch\n")
    base = None
    for n in sizes:
        wall = run_size(n, 19100 + n)
        if wall is None:
            continue
        if n == 1:
            base = wall
        per = wall / n
        ratio = f"{wall / base:.1f}x the single writer" if base else ""
        print(f"  {n:3d} writers: {wall:7.0f} ms wall, {per:5.1f} ms each {ratio}")
        # Printed, not asserted: this box's spread is 4x (#530) and a threshold on it would fail
        # for the machine rather than for the code.

    print(f"\n{len(failures)} failed" if failures else "\nconcurrent writes all succeed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
