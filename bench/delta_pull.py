#!/usr/bin/env python3
"""A pull sends only what the caller does not already have.

The roadmap said there was no delta-only path between two stores: `remote pull` sends a bundle, and the
bundle was assumed to be the whole branch every time. It is not. `/v1/bundle` takes a `have` list - one
comma separated parameter - and cuts what the caller already holds.

Measured on a store with 40 changesets:

    no have                3798 bytes
    have = all 40            62 bytes     1.6% of the full bundle
    have = the 20 newest   1916 bytes    50.4%

Two things this pins that a test would not: the parameter is comma separated in ONE parameter, not
repeated `have=` pairs (repeated pairs make the server read only the last, which looks like the feature
is missing), and the saving is proportional to what the caller lacks rather than binary.

Run: python3 bench/delta_pull.py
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
    d = tempfile.mkdtemp(prefix="gesta-delta-")
    port = 19274
    srv = None
    try:
        def run(*a):
            return subprocess.run([ZF, *a], cwd=d, capture_output=True, text=True, timeout=600)

        run("init")
        for i in range(40):
            with open(os.path.join(d, f"f{i % 10}.txt"), "w") as fh:
                fh.write(f"content {i}\n" * 20)
            run("changeset", "create", f"change {i}", "--commit")

        ids = [c["id"] for c in json.loads(run("log", "--limit", "100", "--json").stdout)]
        note(len(ids) == 40, "the fixture holds 40 changesets", str(len(ids)))
        token = run("remote", "token", "add", "read", "reader").stdout.splitlines()[1].strip()

        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)],
                               cwd=d, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                socket.create_connection(("127.0.0.1", port), 0.3).close()
                break
            except Exception:
                time.sleep(0.05)

        def size(path):
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=90)
            c.request("GET", path, headers={"Authorization": "Bearer " + token})
            r = c.getresponse()
            body = r.read()
            return r.status, len(body)

        status, full = size("/v1/bundle?branch=main")
        note(status == 200 and full > 1000, "the full bundle is real", f"{full} bytes")

        status, everything = size("/v1/bundle?branch=main&have=" + ",".join(ids))
        note(status == 200, "a caller that has everything still gets a 200", str(status))
        note(everything < full * 0.10,
             "and gets almost nothing back", f"{everything} bytes, {100 * everything / full:.1f}% of full")

        status, half = size("/v1/bundle?branch=main&have=" + ",".join(ids[:20]))
        note(half < full * 0.75 and half > everything,
             "having half the history halves the transfer",
             f"{half} bytes, {100 * half / full:.0f}% of full")

        status, repeated = size(
            "/v1/bundle?branch=main&" + "&".join("have=" + i for i in ids)
        )
        note(repeated > everything,
             "repeated have= parameters are not the same thing, which is the trap",
             f"{repeated} bytes vs {everything}")
    finally:
        if srv and srv.poll() is None:
            srv.terminate()
            try:
                srv.wait(10)
            except Exception:
                srv.kill()
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\na pull sends what the caller lacks, not the branch")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
