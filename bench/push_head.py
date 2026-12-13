#!/usr/bin/env python3
"""Prove the push precondition over a socket, not only in a unit test.

Two things the unit test cannot see and this can: what a real server answers to a bundle posted
with a stale `Expect-Head`, and what the CLI's exit code is when a push loses a race. Both are
asserted from output, and the helper exits non-zero when either is not what the protocol says.

Run: python3 bench/push_head.py [path-to-gesta]
"""
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

GESTA = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/gesta")
fails = 0


def say(ok, name, detail=""):
    global fails
    if not ok:
        fails += 1
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}{('  ' + str(detail)) if detail else ''}")


def run(args, cwd, timeout=120):
    p = subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=timeout)
    return p.returncode, (p.stdout or "") + (p.stderr or "")


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def raw_post(port, path, body, headers):
    """A request written by hand: the server's answer must not depend on our own client."""
    head = [f"POST {path} HTTP/1.1", f"Host: 127.0.0.1:{port}"]
    head += [f"{k}: {v}" for k, v in headers.items()]
    head += [f"Content-Length: {len(body)}", "Connection: close", "", ""]
    s = socket.create_connection(("127.0.0.1", port), timeout=30)
    s.sendall("\r\n".join(head).encode() + body)
    chunks = []
    while True:
        data = s.recv(65536)
        if not data:
            break
        chunks.append(data)
    s.close()
    raw = b"".join(chunks)
    status = int(raw.split(b" ")[1]) if raw else 0
    return status, raw.decode("latin-1")


def main():
    root = tempfile.mkdtemp(prefix="gesta-push-head-")
    try:
        srv = os.path.join(root, "srv")
        os.makedirs(srv)
        rc, out = run([GESTA, "init"], srv)
        say(rc == 0, "the store initialises", out.strip()[:120])
        run([GESTA, "branch", "create", "main"], srv)
        with open(os.path.join(srv, "base.txt"), "w") as fh:
            fh.write("base\n")
        run([GESTA, "add", "base.txt"], srv)
        rc, out = run([GESTA, "changeset", "create", "base", "--author", "t", "--commit"], srv)
        say(rc == 0, "a base changeset exists", out.strip()[:120])

        port = free_port()
        serve = subprocess.Popen(
            [GESTA, "serve", "--port", str(port)],
            cwd=srv,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        ready = False
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    ready = True
                    break
            except OSError:
                time.sleep(0.1)
        say(ready, "the server answers on the port")
        if not ready:
            return
        try:
            # The head the store holds: the same row the server reads when it checks a push.
            rc, out = run([GESTA, "branch", "list"], srv)
            head = ""
            for line in out.splitlines():
                for token in line.split():
                    if token.startswith("head="):
                        head = token.split("=", 1)[1]
            say(head.startswith("cs"), "the branch head is readable", head or out.strip()[:120])

            # A stale precondition is refused before the body could be decoded: the body here is
            # not a bundle, so a decoder error would mean the check came second.
            status, text = raw_post(
                port,
                "/v1/bundle?branch=main",
                b"not a bundle at all",
                {"Expect-Head": "cs0000000000"},
            )
            body = text.split("\r\n\r\n", 1)[-1]
            say(status == 409, "a stale Expect-Head is refused with 409", status)
            say(
                "prepared against" in body and "is at " in body,
                "the refusal names both heads",
                body.strip()[:160],
            )
            say("bundle" not in body.lower(), "the body was not decoded", body.strip()[:120])

            # The head the store holds passes the check, and the same non-bundle body then fails
            # in the decoder: that is the control that the check is not refusing everything.
            status, text = raw_post(
                port, "/v1/bundle?branch=main", b"not a bundle at all", {"Expect-Head": head}
            )
            body = text.split("\r\n\r\n", 1)[-1]
            say(status != 409, "the head the store holds passes the check", status)

            # And the CLI: two clones of one branch, both push, the second loses.
            a = os.path.join(root, "a")
            b = os.path.join(root, "b")
            rc, out = run([GESTA, "remote", "clone", f"http://127.0.0.1:{port}", a], root)
            say(rc == 0, "clone a over http", out.strip()[:120])
            rc, out = run([GESTA, "remote", "clone", f"http://127.0.0.1:{port}", b], root)
            say(rc == 0, "clone b over http", out.strip()[:120])
            for d, name in ((a, "a.txt"), (b, "b.txt")):
                with open(os.path.join(d, name), "w") as fh:
                    fh.write(name)
                run([GESTA, "add", name], d)
                run([GESTA, "changeset", "create", name, "--author", "t", "--commit"], d)
            rc, out = run([GESTA, "remote", "push"], a)
            say(rc == 0, "the first push lands", out.strip()[:120])
            rc, out = run([GESTA, "remote", "push"], b)
            say(rc == 6, "a push that lost the race exits 6", f"rc={rc} {out.strip()[:160]}")
            say(
                "pull first" in out,
                "the refusal says what to do",
                out.strip()[:160],
            )
        finally:
            serve.terminate()
            try:
                serve.wait(timeout=10)
            except subprocess.TimeoutExpired:
                serve.kill()
    finally:
        shutil.rmtree(root, ignore_errors=True)

    print(f"push_head: {'PASS' if fails == 0 else 'FAIL'} ({fails} failed)")
    sys.exit(0 if fails == 0 else 1)


if __name__ == "__main__":
    main()
