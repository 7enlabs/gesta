#!/usr/bin/env python3
"""A push that arrives while another writer holds the store's write lock.

SQLite answers a second writer with SQLITE_BUSY, and a server that turns that into a 500 makes a
lock contention look like a broken store. The connection opens with `PRAGMA busy_timeout=30000`
(`src/store/mod.rs`), so a push that races a writer holding the lock for a few seconds has to wait
and then land, not fail. This holds a real `BEGIN IMMEDIATE` on `branch` for three seconds and
checks what the push answered, how long it took, and where the branch ended.

Run: python3 bench/lock_wait.py [path-to-gesta]
"""
import json
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

GESTA = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/gesta")
HOLD_FOR = 3.0
fails = 0


def say(ok, name, detail=""):
    global fails
    if not ok:
        fails += 1
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}" + (f"  {detail}" if detail else ""))


def run(args, cwd, timeout=180):
    r = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, timeout=timeout)
    return r.returncode, (r.stdout + r.stderr).strip()


def head_of(repo):
    rc, out = run(["status", "--json"], repo)
    if rc != 0:
        return None
    try:
        return json.loads(out).get("head")
    except json.JSONDecodeError:
        return None


def commit(repo, name, body, message):
    with open(os.path.join(repo, name), "w") as fh:
        fh.write(body)
    return run(["changeset", "create", message, "--author", "t", "--commit"], repo)


root = tempfile.mkdtemp(prefix="gesta-lock-")
srv = os.path.join(root, "srv")
os.makedirs(srv)
say(run(["init"], srv)[0] == 0, "the server repository initialises")
rc, out = commit(srv, "base.txt", "base\n", "base")
say(rc == 0, "a repository with one commit exists", out[:120])

s = socket.socket()
s.bind(("127.0.0.1", 0))
port = s.getsockname()[1]
s.close()
serve = subprocess.Popen([GESTA, "serve", "--port", str(port)], cwd=srv,
                         stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
try:
    up = False
    for _ in range(150):
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            up = True
            break
        except OSError:
            time.sleep(0.1)
    say(up, "the server answers on its port", f"port={port}")

    cli = os.path.join(root, "cli")
    rc, out = run(["remote", "clone", f"http://127.0.0.1:{port}", cli], root)
    say(rc == 0, "a client can clone it", out[:120])
    rc, out = commit(cli, "c.txt", "c\n", "c")
    say(rc == 0, "the client has a changeset to push", out[:120])
    local_head = head_of(cli)

    db = os.path.join(srv, ".gesta", "gesta.db")
    held = threading.Event()

    def hold():
        c = sqlite3.connect(db, timeout=60)
        try:
            c.execute("BEGIN IMMEDIATE")
            c.execute("UPDATE branches SET created_at = created_at WHERE name = 'main'")
            held.set()
            time.sleep(HOLD_FOR)
            c.commit()
        finally:
            c.close()

    t = threading.Thread(target=hold)
    t.start()
    held.wait(timeout=10)
    say(held.is_set(), "a second writer holds BEGIN IMMEDIATE on the store")
    time.sleep(0.3)
    started = time.monotonic()
    rc, out = run(["remote", "push"], cli)
    waited = time.monotonic() - started
    t.join(timeout=60)

    say(rc == 0, "a push against a held lock waits and lands", f"rc={rc} {out[:200]}")
    say(waited >= HOLD_FOR - 0.5, "it waited for the writer instead of failing fast", f"waited={waited:.1f}s")
    say("database is locked" not in out.lower(), "the lock never surfaced as a raw SQLite error", out[:120])
    say(local_head is not None and head_of(srv) == local_head,
        "the branch ended on the commit the push carried", f"local={local_head} server={head_of(srv)}")

    rc, out = run(["remote", "push"], cli)
    say(rc == 0 and "0 changeset(s)" in out,
        "a second push has nothing left to send", f"rc={rc} {out[:120]}")
    say(head_of(srv) == local_head, "the branch did not move on the empty push")
finally:
    serve.terminate()
    serve.wait(timeout=10)
    shutil.rmtree(root, ignore_errors=True)

# The other side of the wait. The first phase shows a push waiting out a lock that ends inside the
# timeout; past the timeout the push cannot land at all, and the answer has to be one the client
# can act on: 503 with Retry-After, not 500, which reads as a defect in the server. A server
# started with GESTA_BUSY_TIMEOUT_MS=800 keeps the check at a second instead of thirty.
root2 = tempfile.mkdtemp(prefix="gesta-lock-timeout-")
srv2 = os.path.join(root2, "srv")
os.makedirs(srv2)
say(run(["init"], srv2)[0] == 0, "a second repository initialises for the timeout side")
rc, out = commit(srv2, "base.txt", "base\n", "base")
say(rc == 0, "the timeout repository has one commit", out[:120])
s2 = socket.socket()
s2.bind(("127.0.0.1", 0))
port2 = s2.getsockname()[1]
s2.close()
serve2 = subprocess.Popen([GESTA, "serve", "--port", str(port2)], cwd=srv2,
                          env=dict(os.environ, GESTA_BUSY_TIMEOUT_MS="800"),
                          stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
try:
    up2 = False
    for _ in range(150):
        try:
            socket.create_connection(("127.0.0.1", port2), timeout=1).close()
            up2 = True
            break
        except OSError:
            time.sleep(0.1)
    say(up2, "the timeout server answers on its port", f"port={port2}")

    cli2 = os.path.join(root2, "cli")
    rc, out = run(["remote", "clone", f"http://127.0.0.1:{port2}", cli2], root2)
    say(rc == 0, "a client can clone the timeout server", out[:120])
    rc, out = commit(cli2, "d.txt", "d\n", "d")
    say(rc == 0, "the second client has a changeset to push", out[:120])

    db2 = os.path.join(srv2, ".gesta", "gesta.db")
    held2 = threading.Event()

    def hold2():
        c = sqlite3.connect(db2, timeout=60)
        try:
            c.execute("BEGIN IMMEDIATE")
            c.execute("UPDATE branches SET created_at = created_at WHERE name = 'main'")
            held2.set()
            time.sleep(3.0)
            c.commit()
        finally:
            c.close()

    t2 = threading.Thread(target=hold2)
    t2.start()
    held2.wait(timeout=10)
    say(held2.is_set(), "a writer holds BEGIN IMMEDIATE past the 800 ms timeout")
    started = time.monotonic()
    rc, out = run(["remote", "push"], cli2)
    waited = time.monotonic() - started
    t2.join(timeout=60)

    say(rc != 0 and "answered 503" in out,
        "a push past the timeout is answered 503", f"rc={rc} {out[:200]}")
    say("500" not in out, "the busy store is not reported as a broken one", out[:160])
    say(0.5 <= waited < 3.0, "it gave up at its configured timeout, not after 30 s", f"waited={waited:.1f}s")
    say("database is locked" in out.lower(),
        "the body still names the lock, so the operator learns why", out[:160])
    rc, out = run(["remote", "push"], cli2)
    say(rc == 0, "the same push lands once the lock is gone", f"rc={rc} {out[:160]}")
finally:
    serve2.terminate()
    serve2.wait(timeout=10)
    shutil.rmtree(root2, ignore_errors=True)

print(f"lock_wait: {'PASS' if fails == 0 else 'FAIL'} ({fails} failed)")
sys.exit(1 if fails else 0)
