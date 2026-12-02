#!/usr/bin/env python3
"""A token scoped to particular paths is refused on the endpoint that serves the whole repository.

`remote token add --scope` says "Paths this token may write", and nothing measured whether the server
enforces it. It does, and it enforces it on the whole-repository read as well, with a message that names
the reason:

    GET /v1/branches   scoped write token   200   the branch list is not content
    GET /v1/bundle     scoped write token   403   "this token is scoped to particular paths, and this
                                                   endpoint serves a whole repository; use the per-file
                                                   read endpoint"
    GET /v1/bundle     unscoped read token  200
    GET /v1/bundle     no token             401

That refusal is the security property: a scoped token cannot pull the repository it is scoped inside, so
it cannot read the paths it does not name. The message matters as much as the status - a 403 that says
"forbidden" teaches the caller nothing and invites a retry with a wider token.

Run: python3 bench/token_scope.py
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
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def main():
    d = tempfile.mkdtemp(prefix="gesta-scope-")
    port = 19236
    srv = None
    try:
        def run(*a):
            return subprocess.run([ZF, *a], cwd=d, capture_output=True, text=True, timeout=180)

        run("init")
        os.makedirs(os.path.join(d, "secret"), exist_ok=True)
        with open(os.path.join(d, "ok.txt"), "w") as fh:
            fh.write("ok\n")
        with open(os.path.join(d, "secret", "b.txt"), "w") as fh:
            fh.write("secret\n")
        run("changeset", "create", "base", "--commit")

        scoped = run("remote", "token", "add", "write", "scoped", "--scope", "ok.txt")
        note(scoped.returncode == 0, "a scoped token can be created", scoped.stdout.splitlines()[0][:40])
        scoped_secret = scoped.stdout.splitlines()[1].strip() if len(scoped.stdout.splitlines()) > 1 else ""
        reader = run("remote", "token", "add", "read", "reader")
        reader_secret = reader.stdout.splitlines()[1].strip() if len(reader.stdout.splitlines()) > 1 else ""
        note(len(scoped_secret) >= 32 and len(reader_secret) >= 32, "both secrets are long enough to be real")

        srv = subprocess.Popen([ZF, "serve", "--bind", "127.0.0.1", "--port", str(port)],
                               cwd=d, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                socket.create_connection(("127.0.0.1", port), 0.3).close()
                break
            except Exception:
                time.sleep(0.05)

        def get(path, token=None):
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
            headers = {"Authorization": "Bearer " + token} if token else {}
            c.request("GET", path, headers=headers)
            r = c.getresponse()
            return r.status, r.read().decode("utf-8", "replace")[:300]

        st, _ = get("/v1/branches", scoped_secret)
        note(st == 200, "a scoped token may still list branches", str(st))

        st, body = get("/v1/bundle?branch=main", scoped_secret)
        note(st == 403, "a scoped token may not fetch the whole repository", str(st))
        note("scoped to particular paths" in body,
             "the refusal names the scope as the reason", body[:80])

        st, _ = get("/v1/bundle?branch=main", reader_secret)
        note(st == 200, "an unscoped read token may fetch it", str(st))

        st, _ = get("/v1/bundle?branch=main")
        note(st == 401, "no token is refused with 401, not 403", str(st))

        # The audit has to agree with the reply. It used to say "allowed" for this request, because the
        # token check records the token's verdict before the route decides about scope - so the one
        # record an operator reads to find out what happened said the opposite of the status code.
        import json as _json

        audit = run("remote", "token", "audit", "--json").stdout
        try:
            doc = _json.loads(audit)
        except _json.JSONDecodeError:
            doc = {}
        events = doc if isinstance(doc, list) else doc.get("events", [])
        refused = [e for e in events if str(e.get("decision")) == "path-refused"]
        note(bool(refused), "the audit records the refusal as path-refused", str(len(refused)))
        note(any("path-scoped" in str(e.get("reason", "")) for e in refused),
             "the audit names the scope as the reason",
             (refused[0].get("reason", "")[:50] if refused else ""))

        listing = run("remote", "token", "list").stdout
        note("scoped" in listing and "clear" in listing,
             "the list shows the scope name and that the secret is stored in clear",
             listing.strip().splitlines()[0][:60] if listing.strip() else "")
    finally:
        if srv and srv.poll() is None:
            srv.terminate()
            try:
                srv.wait(10)
            except Exception:
                srv.kill()
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\na scoped token cannot pull what it is scoped inside")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
