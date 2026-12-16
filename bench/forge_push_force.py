#!/usr/bin/env python3
"""A non-fast-forward forge push is refused locally unless --force is passed.

The receive-pack protocol has no "force" bit: git decides on the client whether to send an update
whose new tip is not a descendant of the old tip, and the server only checks that `old` matches what
it holds. A client that sends every update without that check force-pushes by default. This bench
drives the real binary against a small receive-pack stand-in which advertises one branch and accepts
any command, so the decision is the client's and nothing in the fake server can hide it.

The force case must send the remote's current id as `old` and the side branch's id as `new`. That is
what git sends for `git push --force`, and it is the only part the server can verify.
"""

import http.server
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading

_PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))


def run(args, cwd, env=None, timeout=120):
    e = dict(os.environ)
    if env:
        e.update(env)
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, env=e, timeout=timeout)


def pkt(payload: bytes) -> bytes:
    return f"{len(payload) + 4:04x}".encode() + payload


def parse_commands(body: bytes):
    """The first pkt-lines of a receive-pack request, up to the flush before the pack."""
    cmds = []
    i = 0
    while i + 4 <= len(body):
        try:
            n = int(body[i : i + 4], 16)
        except ValueError:
            break
        if n == 0:
            break
        if n < 4 or i + n > len(body):
            break
        line = body[i + 4 : i + n].decode("utf-8", "replace").strip()
        i += n
        if line.startswith("PACK"):
            break
        head = line.split("\0", 1)[0]
        parts = head.split()
        if len(parts) >= 3:
            cmds.append((parts[0], parts[1], parts[2]))
    return cmds


class StandIn:
    def __init__(self):
        self.old = "0" * 40
        self.posts = []
        stand = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                pass

            def do_GET(self):
                if "service=git-receive-pack" not in self.path:
                    self.send_error(404)
                    return
                line = f"{stand.old} refs/heads/main\0report-status ofs-delta thin-pack\n".encode()
                body = pkt(b"# service=git-receive-pack\n") + b"0000" + pkt(line) + b"0000"
                self.send_response(200)
                self.send_header("Content-Type", "application/x-git-receive-pack-advertisement")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(n)
                cmds = parse_commands(raw)
                stand.posts.append(cmds)
                for old, new, _name in cmds:
                    if new == "0" * 40:
                        continue
                    stand.old = new
                report = pkt(b"unpack ok\n") + pkt(b"ok refs/heads/main\n") + b"0000"
                self.send_response(200)
                self.send_header("Content-Type", "application/x-git-receive-pack-result")
                self.send_header("Content-Length", str(len(report)))
                self.end_headers()
                self.wfile.write(report)

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def start(self):
        self.thread.start()

    def stop(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def export_head(src, base, branch):
    where = os.path.join(base, "export-" + branch)
    shutil.rmtree(where, ignore_errors=True)
    r = run([ZF, "git", "export", where], src)
    if r.returncode != 0:
        raise RuntimeError(f"export failed: {r.stdout}{r.stderr}")
    r = run(["git", "rev-parse", branch], where)
    if r.returncode != 0:
        raise RuntimeError(f"rev-parse {branch} failed: {r.stderr}")
    return r.stdout.strip()


def commit(src, name, body, message):
    with open(os.path.join(src, name), "w") as fh:
        fh.write(body)
    made = run([ZF, "changeset", "create", message, "--json"], src)
    m = re.search(r"\b(cs[0-9a-f]{6,})\b", made.stdout)
    if not m:
        raise RuntimeError(f"no changeset id: {made.stdout}{made.stderr}")
    done = run([ZF, "changeset", "commit", m.group(1)], src)
    if done.returncode != 0:
        raise RuntimeError(f"commit failed: {done.stdout}{done.stderr}")


def main() -> int:
    if not os.path.exists(ZF):
        print(f"binary not found: {ZF}")
        return 1
    if shutil.which("git") is None:
        print("git is not installed, so the export cannot be read: skipped")
        return 0

    base = tempfile.mkdtemp(prefix="forge-force-")
    src = os.path.join(base, "src")
    os.makedirs(src)
    stand = StandIn()
    stand.start()
    try:
        if run([ZF, "init"], src).returncode != 0:
            print("gesta init failed")
            return 1
        commit(src, "f.txt", "A\n", "A")
        run([ZF, "branch", "create", "side"], src)
        run([ZF, "branch", "switch", "side"], src)
        commit(src, "f.txt", "B\n", "B")
        sha_b = export_head(src, base, "side")
        run([ZF, "branch", "switch", "main"], src)
        commit(src, "f.txt", "C\n", "C")
        sha_c = export_head(src, base, "main")

        url = f"http://127.0.0.1:{stand.port}/repo"
        stand.old = sha_c
        stand.posts.clear()
        plain = run(
            [ZF, "forge", "push", url, "side", "--remote-ref", "refs/heads/main"],
            src,
            env={"GESTA_FORGE_TOKEN": "dummy"},
        )
        text = (plain.stdout + plain.stderr).strip()
        refused = plain.returncode != 0 and "--force" in text and "non-fast-forward" in text
        posted = bool(stand.posts)
        print(f"  [{ 'PASS' if refused and not posted else 'FAIL' }] non-fast-forward push is refused before sending")
        if not (refused and not posted):
            print(f"         rc={plain.returncode} posts={len(stand.posts)} out={text[:240]!r}")

        stand.old = sha_c
        stand.posts.clear()
        forced = run(
            [ZF, "forge", "push", url, "side", "--remote-ref", "refs/heads/main", "--force"],
            src,
            env={"GESTA_FORGE_TOKEN": "dummy"},
        )
        ftxt = (forced.stdout + forced.stderr).strip()
        cmds = stand.posts[0] if stand.posts else []
        sent = cmds == [(sha_c, sha_b, "refs/heads/main")]
        print(f"  [{ 'PASS' if forced.returncode == 0 and sent else 'FAIL' }] --force sends old=remote new=side")
        if not (forced.returncode == 0 and sent):
            print(f"         rc={forced.returncode} cmds={cmds} out={ftxt[:240]!r}")

        ok = refused and not posted and forced.returncode == 0 and sent
        print("2/2 forge push force checks pass" if ok else "forge push force checks failed")
        return 0 if ok else 1
    finally:
        stand.stop()
        shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
