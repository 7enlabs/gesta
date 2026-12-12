#!/usr/bin/env python3
"""A read-only replica refuses every write and still serves a clone.

The topology is one primary and read replicas; a replica that accepts a write diverges with no merge
protocol behind it. This checks the refusal on the routes that matter and that a clone still works,
because a guard that also blocks `git-upload-pack` would look like a safe replica and be useless.

What it does not check: replication itself. `bench/replicate.py` drives that chain; this is the mode.
"""

import http.client
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))
PORT = 19410

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=120)


def wait_port(port, seconds=25):
    for _ in range(seconds * 20):
        try:
            socket.create_connection(("127.0.0.1", port), 0.3).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def request(method, path, body=None):
    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=30)
    headers = {"Content-Type": "application/json"} if body is not None else {}
    conn.request(method, path, body=body, headers=headers)
    resp = conn.getresponse()
    data = resp.read()
    conn.close()
    return resp.status, data


def main():
    d = tempfile.mkdtemp(prefix="gesta-readonly-")
    srv = None
    try:
        note(zf(d, "init").returncode == 0, "the repository was created")
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("one\n")
        created = zf(d, "changeset", "create", "base", "--commit")
        note(created.returncode == 0, "a commit was written to the primary")

        srv = subprocess.Popen(
            [ZF, "serve", "--read-only", "--bind", "127.0.0.1", "--port", str(PORT), "--quiet"],
            cwd=d,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        note(wait_port(PORT), "the read-only server came up")

        status, _ = request("GET", "/v1/health")
        note(status == 200, "a read is served", f"GET /v1/health -> {status}")

        status, body = request("POST", "/v1/changeset", "{}")
        note(status == 403, "a changeset write is refused", f"POST /v1/changeset -> {status}")
        note(b"read-only replica" in body, "the refusal names the reason", body[:80].decode("utf8", "replace"))

        clone_dir = os.path.join(d, "clone")
        clone = subprocess.run(
            ["git", "clone", "-q", f"http://127.0.0.1:{PORT}/repo.git", clone_dir],
            capture_output=True,
            text=True,
            timeout=120,
        )
        note(clone.returncode == 0, "git clone succeeds against the replica", clone.stderr[-120:])
        cloned = os.path.join(clone_dir, "a.txt")
        content = open(cloned).read().strip() if os.path.exists(cloned) else ""
        note(content == "one", "the clone holds the content", content)

        subprocess.run(["git", "config", "user.name", "bench"], cwd=clone_dir, check=False)
        subprocess.run(["git", "config", "user.email", "bench@example.com"], cwd=clone_dir, check=False)
        with open(cloned, "a") as fh:
            fh.write("two\n")
        subprocess.run(["git", "add", "a.txt"], cwd=clone_dir, check=False)
        subprocess.run(["git", "commit", "-q", "-m", "two"], cwd=clone_dir, check=False)
        push = subprocess.run(
            ["git", "push", "origin", "main"],
            cwd=clone_dir,
            capture_output=True,
            text=True,
            timeout=120,
        )
        note(push.returncode != 0, "a push is refused", f"git push rc={push.returncode}")
        note(
            "403" in (push.stderr + push.stdout),
            "the refusal is a 403, not a hang or a 500",
            (push.stderr + push.stdout)[-120:],
        )
    finally:
        if srv:
            srv.terminate()
            try:
                srv.wait(10)
            except subprocess.TimeoutExpired:
                srv.kill()
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\na read-only replica refuses writes and serves clones")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
