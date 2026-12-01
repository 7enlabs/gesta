#!/usr/bin/env python3
"""What a request body costs the server, and what the ceiling multiplies it by.

A request body is held **whole** in memory before it is parsed: `read_request_generic` grows a `Vec`
until `Content-Length` is satisfied. `MAX_BODY` caps one body and `MAX_CONNECTIONS` caps how many are
in flight, and nothing caps their product, so the real ceiling on memory is the two multiplied.

Measured on a 4 vCPU box with 7.9 GB of RAM:

    body 256 MB, sent to POST /v1/bundle  ->  peak RSS 264 MB, +257 for a 256 MB body
    RSS grows 1:1 with bytes sent         ->  1 MB: 8 MB, 129 MB: 136 MB, 225 MB: 232 MB
    released afterwards                   ->  8 MB, so it is not a leak, it is a peak

128 x 512 MB = 64 GB, eight times the RAM of the box this was measured on. This script measures the
per-body cost and prints the product, so the number is on record rather than inferred.

Run: python3 bench/request_body_memory.py
"""

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def rss_mb(pid):
    try:
        with open(f"/proc/{pid}/status") as fh:
            for line in fh:
                if line.startswith("VmRSS"):
                    return int(line.split()[1]) // 1024
    except OSError:
        pass
    return -1


def wait_port(port, seconds=25):
    for _ in range(seconds * 10):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.1)
    return False


def main():
    d = tempfile.mkdtemp(prefix="gesta-body-")
    try:
        subprocess.run([ZF, "init"], cwd=d, capture_output=True, check=True, timeout=120)
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("x\n")
        subprocess.run([ZF, "changeset", "create", "c", "--commit"], cwd=d,
                       capture_output=True, check=True, timeout=120)
        tok_run = subprocess.run([ZF, "remote", "token", "add", "write", "bench"], cwd=d,
                                 capture_output=True, text=True, timeout=120)
        note(tok_run.returncode == 0, "a write token could be created", tok_run.stderr.strip()[:70])
        with open(os.path.join(d, ".gesta", "auth")) as fh:
            token = fh.read().split(":")[0]

        port = 18900
        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)], cwd=d,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            note(wait_port(port), "the server came up")
            base = rss_mb(srv.pid)
            note(base > 0, "the server's RSS can be read", f"{base} MB")

            mb = 256
            chunk = b"x" * (1024 * 1024)
            peak = [base]
            stop = threading.Event()

            def watch():
                while not stop.is_set():
                    v = rss_mb(srv.pid)
                    if v > peak[0]:
                        peak[0] = v
                    time.sleep(0.02)

            watcher = threading.Thread(target=watch)
            watcher.start()
            try:
                s = socket.create_connection(("127.0.0.1", port), 20)
                s.sendall(
                    f"POST /v1/bundle HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n"
                    f"Content-Length: {mb * 1024 * 1024}\r\n\r\n".encode()
                )
                for i in range(mb):
                    s.sendall(chunk)
                    if i % 64 == 0:
                        time.sleep(0.004)
                try:
                    s.settimeout(30)
                    s.recv(200)
                except OSError:
                    pass
                s.close()
            except OSError as e:
                note(False, "the body could be sent", str(e))
            finally:
                stop.set()
                watcher.join()

            grew = peak[0] - base
            # The body is the dominant cost and the growth is measured at 1:1. Allow slack for the
            # allocator's bookkeeping, but a body that costs a quarter of its size would mean the
            # server streams and this measurement no longer describes it.
            note(
                grew >= mb // 2,
                f"a {mb} MB body costs at least half its size in RSS",
                f"+{grew} MB",
            )
            note(
                grew <= mb * 2,
                f"a {mb} MB body costs no more than twice its size in RSS",
                f"+{grew} MB",
            )
            time.sleep(1.0)
            after = rss_mb(srv.pid)
            note(
                after < base + mb // 2,
                "the memory is released when the request ends",
                f"{after} MB after, {peak[0]} MB peak",
            )

            max_body_mb = 512
            max_conn = 128
            print(f"\n  one body  {mb} MB -> peak +{grew} MB RSS")
            print(f"  the ceiling is {max_conn} connections x {max_body_mb} MB = "
                  f"{max_conn * max_body_mb // 1024} GB, with nothing capping the product")
        finally:
            srv.terminate()
            try:
                srv.wait(10)
            except subprocess.TimeoutExpired:
                srv.kill()
    finally:
        import shutil
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\nthe cost of a request body is as expected")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
