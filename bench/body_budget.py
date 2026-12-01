#!/usr/bin/env python3
"""The two ceilings multiplied: a total budget for request bodies in memory.

`MAX_BODY` capped one body at 512 MB and `MAX_CONNECTIONS` capped 128 in flight, and nothing capped
their product - so the real ceiling on memory was **64 GB**, eight times the RAM of the box this was
measured on:

    256 MB body        peak RSS +250 MB, 1:1 with bytes sent
    after the request   back to 8 MB, so it is a peak and not a leak

A total budget (1 GiB) rather than a smaller `MAX_BODY`, because a single big body is legitimate: a
400 MB clone works today (20.0 s) and a lower per-body cap would refuse it. What is not legitimate is
128 of them at once.

Measured after:

    3 x 512 MB at once   peak RSS 1008 MB   (budget 1024 MB)
    a 1200 MB body       refused from the header alone, socket closed
    a 4 MB body after    accepted and read          <- the budget was not left spent

## The bug this bench found in its own first version

The guard was held by the body reader, which returns **while the body is still in memory**. Three
rejected bodies therefore left the budget fully spent, and the next small request was refused with
nothing holding the memory. The guard now lives on the `Request`, beside the body it accounts for.

Run: python3 bench/body_budget.py
"""

import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

BUDGET_MB = 1024
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=300)


def wait_port(port, seconds=25):
    for _ in range(seconds * 20):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def rss_mb(pid):
    try:
        with open(f"/proc/{pid}/status") as fh:
            for line in fh:
                if line.startswith("VmRSS"):
                    return int(line.split()[1]) // 1024
    except OSError:
        pass
    return -1


def post(port, token, mb, hold=0.0):
    """Send a body of `mb` megabytes. Returns (status, reply) or (-1, reason)."""
    try:
        s = socket.create_connection(("127.0.0.1", port), 60)
        s.sendall(
            f"POST /v1/bundle HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n"
            f"Content-Length: {mb * 1024 * 1024}\r\n\r\n".encode()
        )
        blob = b"x" * (1024 * 1024)
        for _ in range(mb):
            s.sendall(blob)
            if hold:
                time.sleep(0.002)
        if hold:
            time.sleep(hold)
        s.settimeout(120)
        data = b""
        while True:
            c = s.recv(65536)
            if not c:
                break
            data += c
        s.close()
        head, _, body = data.partition(b"\r\n\r\n")
        return int(head.split()[1]), body[:200]
    except (ConnectionResetError, BrokenPipeError) as e:
        return -2, type(e).__name__.encode()
    except OSError as e:
        return -1, str(e).encode()


def main():
    d = tempfile.mkdtemp(prefix="gesta-budget-")
    srv = None
    try:
        zf(d, "init")
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("a\n")
        zf(d, "changeset", "create", "c", "--commit")
        tok_run = zf(d, "remote", "token", "add", "write", "bench")
        note(tok_run.returncode == 0, "a write token could be created", tok_run.stderr.strip()[:70])
        with open(os.path.join(d, ".gesta", "auth")) as fh:
            token = fh.read().split(":")[0]

        port = 19701
        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)], cwd=d,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        note(wait_port(port), "the server came up")
        base = rss_mb(srv.pid)

        # Three bodies, together larger than the budget. Started together so they overlap.
        peak = [base]
        stop = threading.Event()

        def watch():
            while not stop.is_set():
                v = rss_mb(srv.pid)
                if v > peak[0]:
                    peak[0] = v
                time.sleep(0.05)

        watcher = threading.Thread(target=watch)
        watcher.start()
        results = []
        threads = [threading.Thread(target=lambda: results.append(post(port, token, 512, hold=2.0)))
                   for _ in range(3)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        stop.set()
        watcher.join()

        print(f"  three 512 MB bodies: peak RSS {peak[0]} MB against a {BUDGET_MB} MB budget")
        note(peak[0] <= BUDGET_MB * 1.5,
             "the budget bounds memory even when the requests together exceed it",
             f"{peak[0]} MB")
        note(any(code == 400 for code, _ in results),
             "a body that would exceed the budget is refused", str([c for c, _ in results]))

        # The budget must not be left spent: a small body still goes through afterwards.
        code, reply = post(port, token, 4)
        note(code == 400 and b"not valid repository data" in reply,
             "a small body is still read after the refusals", f"{code} {reply[:60]!r}")

        # And a body larger than the whole budget is refused at the header, before it is sent.
        over = socket.create_connection(("127.0.0.1", port), 30)
        over.sendall(
            f"POST /v1/bundle HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n"
            f"Content-Length: {(BUDGET_MB + 200) * 1024 * 1024}\r\n\r\n".encode()
        )
        whole = b""
        over.settimeout(10)
        try:
            while True:
                c = over.recv(4096)
                if not c:
                    break
                whole += c
        except OSError:
            pass
        over.close()
        # Two ceilings answer this, and the per-body one speaks first: a body over MAX_BODY is refused
        # for being one body, before the budget is even consulted. Either message means the socket was
        # answered before the body was read, which is the property under test.
        note(b"the 512 MB this server accepts" in whole or b"would put more than" in whole,
             "an oversized body is refused before it is sent", whole[-120:])
    finally:
        if srv:
            srv.terminate()
            try:
                srv.wait(10)
            except subprocess.TimeoutExpired:
                srv.kill()
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\nthe in-flight body budget bounds memory and gives the bytes back")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
