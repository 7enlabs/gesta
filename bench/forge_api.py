#!/usr/bin/env python3
"""Do pull requests, CI checks and branch protection work against a real HTTP API?

The REST client has paths, headers, a token and four response shapes; a unit test over parsed JSON
would prove none of them. This starts a fake GitHub API on a loopback port, points the CLI at it with
`--api`, and reads what the client actually sent: the method, the path, the bearer token, and the
JSON body of the pull request.

Ten checks:

  a pull request is opened with the fields the flags named
  the client sends the token it was given, and no call succeeds without one
  the list is read and printed
  one pull request is read by number
  CI is success for a green commit, failure for a red one, pending while a check runs
  an empty combined status does not turn a green commit pending, and a populated one still counts
  branch protection names its required checks, reviews and admin rule
  an unprotected branch is reported as such
  a 403 from the forge reaches the caller with the scope hint
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))
TOKEN = "test-token"

SEEN = []


def pr(number, title, head, base, state="open", draft=False):
    return {
        "number": number,
        "title": title,
        "state": state,
        "draft": draft,
        "html_url": f"https://github.com/o/r/pull/{number}",
        "head": {"ref": head, "sha": f"sha-{head}"},
        "base": {"ref": base},
        "mergeable": True,
    }


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def _send(self, code, body):
        raw = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _auth_ok(self):
        return self.headers.get("Authorization") == f"Bearer {TOKEN}"

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        SEEN.append((self.command, self.path, body.decode("utf-8", "replace")))
        if not self._auth_ok():
            return self._send(401, {"message": "Bad credentials"})
        if self.path == "/repos/o/r/pulls":
            try:
                sent = json.loads(body)
            except json.JSONDecodeError:
                return self._send(422, {"message": "invalid JSON"})
            return self._send(201, pr(7, sent.get("title", ""), sent.get("head", ""), sent.get("base", ""), draft=sent.get("draft", False)))
        if self.path == "/repos/o/denied/pulls":
            return self._send(403, {"message": "Resource not accessible by personal access token"})
        return self._send(404, {"message": "not found"})

    def do_GET(self):
        SEEN.append((self.command, self.path, ""))
        if not self._auth_ok():
            return self._send(401, {"message": "Bad credentials"})
        path = self.path.split("?")[0]
        if path == "/repos/o/r/pulls":
            return self._send(200, [pr(7, "Add the check", "feature", "main"), pr(9, "Fix the gate", "fix", "main")])
        if path == "/repos/o/r/pulls/7":
            return self._send(200, pr(7, "Add the check", "feature", "main"))
        if path == "/repos/o/r/commits/good/check-runs":
            return self._send(200, {"check_runs": [
                {"name": "gate (linux)", "status": "completed", "conclusion": "success", "details_url": "https://ci/1"},
                {"name": "build (windows)", "status": "completed", "conclusion": "success", "details_url": "https://ci/2"},
            ]})
        if path == "/repos/o/r/commits/bad/check-runs":
            return self._send(200, {"check_runs": [
                {"name": "gate (linux)", "status": "completed", "conclusion": "success"},
                {"name": "build (windows)", "status": "completed", "conclusion": "failure"},
            ]})
        if path == "/repos/o/r/commits/legacy/check-runs":
            return self._send(200, {"check_runs": []})
        if path == "/repos/o/r/commits/wait/check-runs":
            return self._send(200, {"check_runs": [
                {"name": "gate (linux)", "status": "in_progress", "conclusion": None},
            ]})
        if path == "/repos/o/r/commits/good/status":
            # GitHub answers `pending` for a combined status with no statuses. The check runs are
            # the evidence here, so a client that counts this answer reports pending for a green
            # commit - which is what happened against the real API.
            return self._send(200, {"state": "pending", "statuses": [], "total_count": 0})
        if path == "/repos/o/r/commits/legacy/status":
            return self._send(200, {
                "state": "failure",
                "statuses": [{"state": "failure", "context": "old-ci"}],
                "total_count": 1,
            })
        if path.endswith("/status"):
            return self._send(200, {"state": "success", "statuses": [], "total_count": 0})
        if path == "/repos/o/r/branches/main/protection":
            return self._send(200, {
                "required_status_checks": {"contexts": ["gate (linux)", "build (windows)"]},
                "required_pull_request_reviews": {"required_approving_review_count": 1},
                "enforce_admins": {"enabled": True},
            })
        if path == "/repos/o/r/branches/dev/protection":
            return self._send(404, {"message": "Branch not protected"})
        return self._send(404, {"message": "not found"})


def run(args, token=True):
    env = dict(os.environ)
    env.pop("GESTA_FORGE_TOKEN", None)
    if token:
        env["GESTA_FORGE_TOKEN"] = TOKEN
    return subprocess.run([ZF] + args, capture_output=True, text=True, env=env, timeout=60)


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    api = f"http://127.0.0.1:{port}"
    base = ["https://github.com/o/r", "--api", api]
    checks = []
    try:
        r = run(["forge", "pr", "create", *base, "--title", "Add the check",
                 "--head", "feature", "--base", "main", "--body", "why", "--json"])
        sent = None
        for method, path, body in SEEN:
            if method == "POST" and path == "/repos/o/r/pulls" and body:
                sent = json.loads(body)
        checks.append(("a pull request is opened with the fields the flags named",
                       r.returncode == 0 and sent == {
                           "title": "Add the check", "head": "feature", "base": "main",
                           "body": "why", "draft": False,
                       } and '"number": 7' in r.stdout,
                       f"rc={r.returncode} sent={sent} out={r.stdout[:120]!r} err={r.stderr[:120]!r}"))

        r = run(["forge", "pr", "list", *base])
        checks.append(("a pull request list is read and printed",
                       r.returncode == 0 and "#7" in r.stdout and "#9" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:160]!r} {r.stderr[:120]!r}"))

        r = run(["forge", "pr", "view", *base, "7"])
        checks.append(("one pull request is read by number",
                       r.returncode == 0 and "feature -> main" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:160]!r}"))

        r = run(["forge", "ci", *base, "--sha", "good"])
        checks.append(("a green commit reports success, exit 0",
                       r.returncode == 0 and "success" in r.stdout and "gate (linux)" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:160]!r}"))

        r = run(["forge", "ci", *base, "--sha", "bad"])
        checks.append(("one failed check is a failure, exit 1",
                       r.returncode == 1 and "failure" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:160]!r}"))

        r = run(["forge", "ci", *base, "--sha", "wait"])
        checks.append(("a running check is pending, exit 2",
                       r.returncode == 2 and "pending" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:160]!r}"))

        r = run(["forge", "ci", *base, "--sha", "legacy"])
        checks.append(("a legacy commit status counts when it has statuses, exit 1",
                       r.returncode == 1 and "failure" in r.stdout and "commit status: failure" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:180]!r}"))

        r = run(["forge", "protection", *base, "--branch", "main"])
        checks.append(("protection names its checks, reviews and admin rule",
                       r.returncode == 0 and "gate (linux)" in r.stdout
                       and "required reviews: 1" in r.stdout and "admins: yes" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:200]!r}"))

        r = run(["forge", "protection", *base, "--branch", "dev"])
        checks.append(("an unprotected branch says so",
                       r.returncode == 0 and "not protected" in r.stdout,
                       f"rc={r.returncode} {r.stdout[:120]!r}"))

        r = run(["forge", "pr", "create", "https://github.com/o/denied",
                 "--api", api, "--title", "x", "--head", "f", "--base", "main"])
        checks.append(("a 403 reaches the caller with the scope hint",
                       r.returncode != 0 and "403" in r.stderr and "scope" in r.stderr,
                       f"rc={r.returncode} err={r.stderr[:220]!r}"))

        r = run(["forge", "pr", "list", *base], token=False)
        checks.append(("no token is refused before any request",
                       r.returncode != 0
                       and ("no token" in r.stderr or "no value" in r.stderr)
                       and "GESTA_FORGE_TOKEN" in r.stderr,
                       f"rc={r.returncode} err={r.stderr[:220]!r}"))
    finally:
        server.shutdown()

    for name, ok, detail in checks:
        print(("  [PASS] " if ok else "  [FAIL] ") + name + ("" if ok else f"  ({detail})"))
    ok = all(c for _, c, _ in checks)
    print()
    print(f"{len(checks)}/{len(checks)} forge API checks pass" if ok else "forge API checks failed")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
