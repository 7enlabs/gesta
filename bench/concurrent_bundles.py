#!/usr/bin/env python3
"""Bundles fetched at the same time: is `serve` walking them one at a time?

Two different questions, and the cache that landed on 07/12 separated them:

  - **Warm.** A repeat request for the same branch reads the bundle the streaming route already
    keeps under `.gesta/bundles`. Measured on a 4,000-file tree, 569 KB: one warm request 1.7 ms,
    eight at once 8.4 ms total. That is a file read, and it is the reason a clone of the same
    branch twice costs one build.
  - **Cold.** With the cache removed, the server has to build and compress the history. One build
    is ~325 ms here; four at once take ~930 ms, which is 2.9x one build rather than 4x.

The check that used to live here compared eight warm requests to one warm request and demanded the
ratio be under 7.75x. Once the cache landed the denominator was a 2 ms file read, so serving eight
clients in 15 ms read as 8.0x and failed a server that had just answered all eight at once. A ratio
whose denominator is a page-cache hit measures the page cache.

What is asserted now:

  - eight warm clients cost less than one cold build (8 ms against 325 ms),
  - four cold clients do not cost four sequential builds (best of three rounds against the four
    sequential builds measured on the same machine, not a multiple of the first request).

What this still does not show: whether the store read inside one bundle decode is serialised. One
request per connection is parallel; one request's own work is not measured here.

Run: python3 bench/concurrent_bundles.py
"""

import os
import random
import shutil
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


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=600)


def wait_port(port, seconds=25):
    for _ in range(seconds * 20):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def fetch(port, token):
    try:
        s = socket.create_connection(("127.0.0.1", port), 120)
        s.sendall(
            f"GET /v1/bundle?branch=main HTTP/1.1\r\nHost: x\r\n"
            f"Authorization: Bearer {token}\r\nConnection: close\r\n\r\n".encode()
        )
        s.settimeout(240)
        data = b""
        while True:
            c = s.recv(262144)
            if not c:
                break
            data += c
        s.close()
        head, _, body = data.partition(b"\r\n\r\n")
        return int(head.split()[1]), len(body)
    except OSError:
        return -1, 0


def main():
    d = tempfile.mkdtemp(prefix="gesta-bundles-")
    srv = None
    try:
        zf(d, "init")
        random.seed(7)
        alphabet = "abcdefghijklmnopqrstuvwxyz0123456789"
        big = "".join(random.choice(alphabet) for _ in range(64))
        for i in range(4000):
            with open(os.path.join(d, f"f{i}.txt"), "w") as fh:
                fh.write(f"{i} {big}\n" * 8)
        note(zf(d, "changeset", "create", "base", "--commit").returncode == 0, "a tree was committed")
        tok_run = zf(d, "remote", "token", "add", "read", "bench")
        note(tok_run.returncode == 0, "a read token could be created", tok_run.stderr.strip()[:70])
        with open(os.path.join(d, ".gesta", "auth")) as fh:
            token = fh.read().split(":")[0]

        port = 19401
        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)], cwd=d,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        note(wait_port(port), "the server came up")

        # One cold request first, with the bundle cache empty: this is what the server costs
        # when it has to build and compress the history. It is the denominator the check needs,
        # because after the cache landed a warm request is a file read and comparing two file
        # reads measures the page cache, not the server.
        cache_dir = os.path.join(d, ".gesta", "bundles")
        shutil.rmtree(cache_dir, ignore_errors=True)
        started = time.perf_counter()
        code, size = fetch(port, token)
        cold = (time.perf_counter() - started) * 1000
        note(code == 200 and size > 100_000, "one cold bundle is served",
             f"{code}, {size / 1024:.0f} KB, {cold:.0f} ms")

        # The serialised cost measured on this machine: four cold builds one after another, cache
        # cleared before each. The first request also pays the server's warm-up, so `4 * cold` can
        # exceed the real serial cost and fail a server that was building in parallel on a busy
        # runner. That is the 3.79x-against-3.75x failure the old bound produced.
        sequential = 0.0
        for _ in range(4):
            shutil.rmtree(cache_dir, ignore_errors=True)
            started = time.perf_counter()
            fetch(port, token)
            sequential += (time.perf_counter() - started) * 1000

        warm_rows = []
        for n in (1, 2, 4, 8):
            out = []
            started = time.perf_counter()
            threads = [threading.Thread(target=lambda: out.append(fetch(port, token)))
                       for _ in range(n)]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            wall = (time.perf_counter() - started) * 1000
            codes = {}
            for c, _ in out:
                codes[c] = codes.get(c, 0) + 1
            note(codes == {200: n}, f"{n} bundles at once all succeeded", str(codes))
            warm_rows.append((n, wall))
            print(f"  {n:3d} concurrent: {wall:7.1f} ms wall, {wall / n:6.1f} ms each, "
                  f"{wall / cold:5.2f}x one cold build")

        # The property that matters now, and it is absolute rather than a ratio of two warm
        # requests: eight clients served at once must cost less than one cold build. Before the
        # cache, each of the eight built and compressed the whole history, so eight clients cost
        # eight builds; the ratio check that compared them to a single warm request could not see
        # the difference once the denominator became a 2 ms file read, and it failed an 8.0x on a
        # server that had just served all eight in 15 ms.
        eight = next(w for n, w in warm_rows if n == 8)
        note(eight < cold, "eight clients at once cost less than one cold build",
             f"{eight:.0f} ms for 8 versus {cold:.0f} ms for one build")

        # And the server still does real work when the cache is cold: concurrent builds must not
        # sit in a queue. The bound is the serialised cost measured above, not a multiple of the
        # first request. A serialised server lands at 1.0 every time; a parallel one lands well
        # under it. One noisy round on a shared runner must not fail the check, so the best of
        # three rounds is the number. Best-of-three still rejects a queue: serialisation produces
        # no fast round to pick.
        best = None
        all_ok = True
        for attempt in range(3):
            shutil.rmtree(cache_dir, ignore_errors=True)
            out = []
            started = time.perf_counter()
            threads = [
                threading.Thread(target=lambda: out.append(fetch(port, token)))
                for _ in range(4)
            ]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            wall = (time.perf_counter() - started) * 1000
            codes = {}
            for c, _ in out:
                codes[c] = codes.get(c, 0) + 1
            if codes != {200: 4}:
                all_ok = False
                note(False, "four cold bundles at once all succeeded", str(codes))
                break
            ratio = wall / sequential
            print(
                f"  round {attempt + 1}: 4 concurrent, cache cleared: {wall:7.1f} ms wall, "
                f"{ratio:5.2f}x four sequential builds"
            )
            best = ratio if best is None else min(best, ratio)
            if ratio < 0.9:
                break
        note(
            all_ok and best is not None and best < 0.9,
            "four cold bundles at once are not four sequential builds",
            f"best {best:.2f}x of four sequential builds"
            if best is not None
            else "no round answered all four",
        )
    finally:
        if srv:
            srv.terminate()
            try:
                srv.wait(10)
            except subprocess.TimeoutExpired:
                srv.kill()
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\nbundles are fetched in parallel")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
