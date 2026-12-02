#!/usr/bin/env python3
"""Malformed input is answered, not crashed on.

The roadmap asked for a fuzz pass over the three places a server parses something it did not write: the
pkt-line framing of the git protocol, a JSON body, and raw bytes that are not UTF-8. The property is not
a particular status code - it is that a bad request never becomes a 500 and never takes the process with
it.

Each case records the status, and the server is asked a clean question afterwards to show it still
answers. A 500 in any row is a failure: the caller sent something wrong, and the server said it was
broken.

Run: python3 bench/fuzz_input.py
"""

import http.client
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def main():
    d = tempfile.mkdtemp(prefix="gesta-fuzz-")
    port = 19261
    srv = None
    try:
        subprocess.run([ZF, "init"], cwd=d, capture_output=True, timeout=120)
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("ok\n")
        subprocess.run([ZF, "changeset", "create", "c", "--commit"], cwd=d, capture_output=True, timeout=120)

        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)],
                               cwd=d, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                socket.create_connection(("127.0.0.1", port), 0.3).close()
                break
            except Exception:
                time.sleep(0.05)

        def raw(method, path, body, headers=None):
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
            c.request(method, path, body=body, headers=headers or {})
            r = c.getresponse()
            return r.status, r.read()[:200]

        cases = [
            ("pkt-line: length prefix that is not hex", "POST", "/git/git-upload-pack",
             b"zzzzgarbage", {"Content-Type": "application/x-git-upload-pack-request"}),
            ("pkt-line: length larger than the body", "POST", "/git/git-upload-pack",
             b"ffff0000", {"Content-Type": "application/x-git-upload-pack-request"}),
            ("pkt-line: negative-looking length", "POST", "/git/git-upload-pack",
             b"-0010000", {"Content-Type": "application/x-git-upload-pack-request"}),
            ("pkt-line: no flush packet at all", "POST", "/git/git-upload-pack",
             b"0008want", {"Content-Type": "application/x-git-upload-pack-request"}),
            ("JSON: 200 levels deep", "POST", "/v1/bundle?branch=main",
             ("[" * 200 + "]" * 200).encode(), {"Content-Type": "application/json"}),
            ("JSON: not JSON at all", "POST", "/v1/bundle?branch=main",
             b"this is not json", {"Content-Type": "application/json"}),
            ("bytes: invalid utf-8 in a body", "POST", "/v1/bundle?branch=main",
             b"\xff\xfe\x00\x01", {"Content-Type": "application/octet-stream"}),
            ("path: an encoded newline", "GET", "/v1/file?path=a%0Ab", None, {}),
        ]

        for label, method, path, body, headers in cases:
            try:
                status, payload = raw(method, path, body, headers)
            except Exception as e:
                status, payload = type(e).__name__, b""
            note(status != 500, f"{label}: not a 500", str(status))
            note(status != 502 and status != 503, f"{label}: not a gateway error", str(status))
            if path == "/git/git-upload-pack":
                # Measured: every malformed upload-pack body is answered 200 with the four bytes
                # `0000` - a flush packet, which is this protocol's "nothing to send". That is the
                # right answer, and asserting it is stronger than asserting "not a 500": it says the
                # server understood the request was empty rather than silently accepting garbage.
                note(payload == b"0000", f"{label}: answered with an empty pack", payload[:12].decode("utf-8", "replace"))

        status, _ = raw("GET", "/v1/branches", None)
        note(status == 200, "the server still answers a clean request afterwards", str(status))
        note(srv.poll() is None, "the process is still running")
    finally:
        if srv and srv.poll() is None:
            srv.terminate()
            try:
                srv.wait(10)
            except Exception:
                srv.kill()
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\nmalformed input is answered, and the server is still there")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
