#!/usr/bin/env python3
"""Does a large upload stay out of the server's memory?

The streaming upload route used to read the whole chunked body into `req.body` and then wrap it in
a `Cursor`, so a 5 GB push needed 5 GB of RAM. The reader now writes the body to a file and the
handler decodes from that file. This builds a 128 MB repository (2,000 files), fetches its bundle
from one server, uploads it to another over a chunked request, and reads the receiving server's
peak RSS from `/proc/<pid>/status` (`VmHWM`, which records the peak, not a sample).

A regression to buffering shows as a peak at least the body size. The new path peaks well below
it because only one bundle line is held at a time.

Run: python3 bench/upload_memory.py
"""
import http.client
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))
FILES = 2000
FILE_BYTES = 64 * 1024


def sh(cmd, cwd=None, timeout=300):
    r = subprocess.run(cmd, cwd=cwd, shell=isinstance(cmd, str), capture_output=True, text=True, timeout=timeout)
    return r.returncode, r.stdout + r.stderr


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def start_server(repo, port):
    p = subprocess.Popen(
        [ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)],
        cwd=repo, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    for _ in range(100):
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            c.request("GET", "/v1/health")
            if c.getresponse().status == 200:
                c.close()
                return p
        except Exception:
            pass
        time.sleep(0.05)
    p.kill()
    raise RuntimeError("server did not start")


def vm_hwm_kb(pid):
    try:
        with open(f"/proc/{pid}/status") as fh:
            for line in fh:
                if line.startswith("VmHWM:"):
                    return int(line.split()[1])
    except OSError:
        pass
    return 0


def main():
    root = tempfile.mkdtemp(prefix="upload-memory-")
    src = os.path.join(root, "src")
    dst = os.path.join(root, "dst")
    bundle = os.path.join(root, "bundle.z")
    a = b = None
    try:
        os.makedirs(src)
        sh([ZF, "init"], src)
        import random
        rng = random.Random(987654321)
        for i in range(FILES):
            with open(os.path.join(src, f"f{i:04d}.bin"), "wb") as fh:
                fh.write(rng.randbytes(FILE_BYTES))
        rc, out = sh([ZF, "changeset", "create", "all", "--author", "t", "--commit"], src)
        if rc != 0:
            print(out[-1000:])
            print("FAIL could not build the source repository")
            return 1

        pa = free_port()
        a = start_server(src, pa)
        c = http.client.HTTPConnection("127.0.0.1", pa, timeout=300)
        c.request("GET", "/v1/bundle?branch=main")
        resp = c.getresponse()
        if resp.status != 200:
            print("FAIL cannot fetch the source bundle", resp.status)
            return 1
        with open(bundle, "wb") as fh:
            while True:
                block = resp.read(64 * 1024)
                if not block:
                    break
                fh.write(block)
        c.close()
        a.terminate()
        a.wait(timeout=10)
        a = None
        size = os.path.getsize(bundle)

        os.makedirs(dst)
        sh([ZF, "init"], dst)
        pb = free_port()
        b = start_server(dst, pb)
        c = http.client.HTTPConnection("127.0.0.1", pb, timeout=600)
        c.putrequest("POST", "/v1/bundle/stream?branch=main")
        c.putheader("Transfer-Encoding", "chunked")
        c.endheaders()
        with open(bundle, "rb") as fh:
            while True:
                block = fh.read(64 * 1024)
                if not block:
                    break
                c.send(b"%x\r\n" % len(block) + block + b"\r\n")
        c.send(b"0\r\n\r\n")
        resp = c.getresponse()
        answer = resp.read().decode("utf-8", "replace")
        c.close()
        peak_kb = vm_hwm_kb(b.pid)
        fsck = sh([ZF, "fsck"], dst)[0]
        shown = subprocess.run([ZF, "show", "f0000.bin"], cwd=dst, capture_output=True)
        ok_show = shown.returncode == 0 and len(shown.stdout) == FILE_BYTES

        print(f"  bundle:                  {size / 1048576:.1f} MiB")
        print(f"  receiving server peak:   {peak_kb / 1024:.1f} MiB")
        print(f"  answer:                  {answer.strip()[:80]}")
        ok = (
            resp.status == 200
            and fsck == 0
            and ok_show
            and peak_kb > 0
            and peak_kb * 1024 < size * 0.6
        )
        print()
        print("PASS" if ok else "FAIL", "a large upload stays out of the server's memory")
        return 0 if ok else 1
    finally:
        for p in (a, b):
            if p is not None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except Exception:
                    p.kill()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
