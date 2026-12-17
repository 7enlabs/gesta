#!/usr/bin/env python3
"""Two writable stores follow each other with `replicate --bidirectional` and lose nothing.

A pair of independent SQLite stores can both take writes. Each runs `remote replicate --once
--bidirectional` against the other; whichever side is behind fast-forwards, whichever is ahead
pushes, and a pair that diverged reports it without overwriting either commit.

Run: python3 bench/active_active.py
"""

import os
import shutil
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _root import bench_root  # noqa: E402

ROOT = bench_root("gesta_active_active")
GESTA = os.environ.get("GESTA_BIN", os.path.join(os.path.dirname(os.path.dirname(
    os.path.abspath(__file__))), "target", "release", "gesta"))

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def run(*args, cwd=None):
    p = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, timeout=180)
    return p.returncode, (p.stdout + p.stderr).strip()


def serve(cwd, port):
    proc = subprocess.Popen(
        [GESTA, "serve", "--bind", "127.0.0.1", "--port", str(port), "--quiet"],
        cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/ready", timeout=2) as r:
                if r.status == 200:
                    return proc, True
        except Exception:
            time.sleep(0.1)
    return proc, False


def write(root, name, text):
    with open(os.path.join(root, name), "w") as fh:
        fh.write(text)
    rc, out = run("changeset", "create", name, "--commit", cwd=root)
    return rc == 0, out


def has(root, file):
    rc, out = run("show", f"main:{file}", cwd=root)
    return rc == 0 and out.strip() != "", out


def main():
    if not os.path.exists(GESTA):
        sys.exit(f"binary not found: {GESTA}")
    shutil.rmtree(ROOT, ignore_errors=True)
    a = os.path.join(ROOT, "a")
    b = os.path.join(ROOT, "b")
    proc_a = proc_b = None
    try:
        for d in (a, b):
            os.makedirs(d)
            note(run("init", cwd=d)[0] == 0, f"init {os.path.basename(d)}")
        ok, out = write(a, "base.txt", "base\n")
        note(ok, "store A commits the base", out)
        proc_a, up = serve(a, 19701)
        note(up, "store A serves")
        if not up:
            return 1

        note(run("remote", "add", "peer", "http://127.0.0.1:19701", cwd=b)[0] == 0,
             "store B points at A")
        rc, out = run("remote", "replicate", "peer", "--once", "--bidirectional", cwd=b)
        note(rc == 0 and "is now" in out, "B adopts A's base in bidirectional mode", out)
        note(has(b, "base.txt")[0], "B materialises base.txt")

        proc_b, up = serve(b, 19702)
        note(up, "store B serves")
        if not up:
            return 1
        note(run("remote", "add", "peer", "http://127.0.0.1:19702", cwd=a)[0] == 0,
             "store A points at B")

        ok, out = write(a, "a1.txt", "from-a\n")
        note(ok, "A commits a local change", out)
        rc, out = run("remote", "replicate", "peer", "--once", "--bidirectional", cwd=a)
        note(rc == 0 and "pushed" in out, "A pushes its commit back to B", out)
        note(has(b, "a1.txt")[0], "B received a1 without a separate fetch")

        ok, out = write(b, "b1.txt", "from-b\n")
        note(ok, "B commits a local change on top", out)
        rc, out = run("remote", "replicate", "peer", "--once", "--bidirectional", cwd=b)
        note(rc == 0 and "pushed" in out, "B pushes its commit back to A", out)
        note(has(a, "b1.txt")[0], "A received b1")
        note(has(a, "a1.txt")[0] and has(b, "b1.txt")[0], "both stores hold both commits")

        rc, out = run("remote", "replicate", "peer", "--once", "--bidirectional", cwd=a)
        note(rc == 0 and "unchanged" in out, "a converged round reports unchanged", out)

        # Deliberate divergence: one local commit on each store without replication in between.
        ok_a, out_a = write(a, "a2.txt", "second-a\n")
        ok_b, out_b = write(b, "b2.txt", "second-b\n")
        note(ok_a and ok_b, "both stores commit while isolated", out_a + " / " + out_b)
        rc_a, out_a = run("remote", "replicate", "peer", "--once", "--bidirectional", cwd=a)
        rc_b, out_b = run("remote", "replicate", "peer", "--once", "--bidirectional", cwd=b)
        note(rc_a == 0 and "diverged" in out_a, "A reports divergence, does not overwrite", out_a)
        note(rc_b == 0 and "diverged" in out_b, "B reports divergence, does not overwrite", out_b)
        note(has(a, "a2.txt")[0] and not has(a, "b2.txt")[0], "A kept its own commit only")
        note(has(b, "b2.txt")[0] and not has(b, "a2.txt")[0], "B kept its own commit only")
    finally:
        for proc in (proc_b, proc_a):
            if proc is not None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
        shutil.rmtree(ROOT, ignore_errors=True)

    if failures:
        print(f"\n{len(failures)} failed")
        return 1
    print("\ntwo writable stores follow each other, diverged heads are left intact")
    return 0


if __name__ == "__main__":
    sys.exit(main())
