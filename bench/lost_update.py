#!/usr/bin/env python3
"""Two pushes that both pass the head check must not both land.

Both clients read head X, both build a bundle on X, both send `Expect-Head: X`. A write lock
held on the store keeps neither able to advance the branch while they decode; when it is
released they apply one after the other. The check is what the store ends up holding: if the
branch is on the second push's head and the first push's changeset is not reachable from it,
the first push reported success and lost the work anyway.

Run: python3 bench/lost_update.py [path-to-gesta]
"""
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time

GESTA = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/gesta")
HOLD_AFTER = float(os.environ.get("HOLD_AFTER", "1.2"))
HOLD_FOR = float(os.environ.get("HOLD_FOR", "9"))
fails = 0


def say(ok, name, detail=""):
    global fails
    if not ok:
        fails += 1
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}{('  ' + str(detail)[:200]) if detail and not ok else ''}")


def run(args, cwd):
    p = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, timeout=180)
    return p.returncode, (p.stdout or "") + (p.stderr or "")


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def head_of(dirpath):
    rc, out = run(["branch", "list"], dirpath)
    for line in out.splitlines():
        for tok in line.split():
            if tok.startswith("head="):
                return tok.split("=", 1)[1]
    return ""


def main():
    root = tempfile.mkdtemp(prefix="gesta-lost-update-")
    serve = None
    try:
        srv = os.path.join(root, "srv")
        os.makedirs(srv)
        run(["init"], srv)
        run(["branch", "create", "main"], srv)
        with open(os.path.join(srv, "base.txt"), "w") as fh:
            fh.write("base\n")
        run(["add", "base.txt"], srv)
        rc, out = run(["changeset", "create", "base", "--author", "t", "--commit"], srv)
        if rc != 0:
            say(False, "base commit", out)
            return 1

        port = free_port()
        serve = subprocess.Popen(
            [GESTA, "serve", "--port", str(port)],
            cwd=srv,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.STDOUT,
        )
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=1).close()
                break
            except OSError:
                time.sleep(0.1)
        else:
            say(False, "server answers", "never accepted a connection")
            return 1

        clones = {}
        for side in ("a", "b"):
            d = os.path.join(root, side)
            rc, out = run(["remote", "clone", f"http://127.0.0.1:{port}", d], root)
            if rc != 0:
                say(False, f"clone {side}", out)
                return 1
            clones[side] = d

        # A bundle big enough that decoding it takes long enough for the other push to
        # reach the write as well.
        blob = os.urandom(30 * 1024 * 1024)
        for side, name in (("a", "a.bin"), ("b", "b.bin")):
            d = clones[side]
            with open(os.path.join(d, name), "wb") as fh:
                fh.write(blob)
            run(["add", name], d)
            rc, out = run(["changeset", "create", name, "--author", "t", "--commit"], d)
            if rc != 0:
                say(False, f"commit {name}", out)
                return 1

        db = os.path.join(srv, ".gesta", "gesta.db")
        pa = subprocess.Popen([GESTA, "remote", "push"], cwd=clones["a"],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        pb = subprocess.Popen([GESTA, "remote", "push"], cwd=clones["b"],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        # Let both get past the head check, then hold the write lock so they queue behind it.
        time.sleep(HOLD_AFTER)
        holder = sqlite3.connect(db, timeout=60)
        holder.execute("BEGIN IMMEDIATE")
        holder.execute("UPDATE branches SET created_at = created_at WHERE name = 'main'")
        time.sleep(HOLD_FOR)
        holder.commit()
        holder.close()

        outa = pa.communicate(timeout=180)
        outb = pb.communicate(timeout=180)
        print(f"  push a rc={pa.returncode} :: {outa[0].strip()[:200]}")
        print(f"  push b rc={pb.returncode} :: {outb[0].strip()[:200]}")

        say(not (pa.returncode == 0 and pb.returncode == 0),
            "exactly one of two racing pushes reports success",
            f"a={pa.returncode} b={pb.returncode}")

        final = head_of(srv)
        conn = sqlite3.connect(db)
        anc = set()
        frontier = [final]
        while frontier:
            cur = frontier.pop()
            if cur in anc:
                continue
            anc.add(cur)
            row = conn.execute("SELECT parent, parent2 FROM changesets WHERE id = ?", (cur,)).fetchone()
            if row:
                frontier.extend([p for p in row if p])
        reach = {}
        for side, name in (("a", "a.bin"), ("b", "b.bin")):
            row = conn.execute("SELECT id FROM changesets WHERE message = ?", (name,)).fetchone()
            if row:
                reach[side] = row[0] in anc
        conn.close()
        say(all(reach.values()), "every changeset that was accepted is reachable from the branch head",
            str(reach))
        won = [s for s in reach if final == head_of(clones[s])]
        say(len(won) == 1, "the branch head is exactly the winner's head", f"won={won} final={final[:12]}")

        print(f"lost_update: {'PASS' if fails == 0 else 'FAIL'} ({fails} failed)")
        return 0 if fails == 0 else 1
    finally:
        if serve:
            serve.terminate()
            try:
                serve.wait(timeout=10)
            except subprocess.TimeoutExpired:
                serve.kill()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
