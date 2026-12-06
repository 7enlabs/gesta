#!/usr/bin/env python3
"""A bundle download that dies halfway must resume, not start over.

`serve` accepts `offset=` on `GET /v1/bundle/stream`. This check puts a proxy between a clone and
the server, sends only the first complete chunk of the first response, and requires the clone to
retry with `offset=<bytes already on disk>` and finish with every file.
"""

import os
import random
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GESTA = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


class Proxy(threading.Thread):
    def __init__(self, upstream, port):
        super().__init__(daemon=True)
        self.upstream = upstream
        self.port = port
        self.requests = []
        self.first_bundle = True
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", port))
        self.sock.listen(20)

    def run(self):
        while True:
            try:
                client, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.forward, args=(client,), daemon=True).start()

    def forward(self, client):
        upstream = None
        try:
            request = b""
            while b"\r\n\r\n" not in request:
                data = client.recv(65536)
                if not data:
                    return
                request += data
            path = request.split(b" ", 2)[1].decode("latin1")
            self.requests.append(path)

            upstream = socket.create_connection(("127.0.0.1", self.upstream), timeout=30)
            upstream.sendall(request)
            response = b""
            while True:
                data = upstream.recv(65536)
                if not data:
                    break
                response += data
            head, body = response.split(b"\r\n\r\n", 1)

            if "/v1/bundle/stream" in path and self.first_bundle:
                self.first_bundle = False
                # Send the first complete chunk, then close without the terminating zero chunk.
                end = body.find(b"\r\n")
                if end < 0:
                    client.close()
                    return
                size = int(body[:end].split(b";")[0], 16)
                keep = end + 2 + size + 2
                client.sendall(head + b"\r\n\r\n" + body[:keep])
                client.close()
                return

            client.sendall(head + b"\r\n\r\n" + body)
        except Exception:
            pass
        finally:
            try:
                client.close()
            except Exception:
                pass
            try:
                if upstream:
                    upstream.close()
            except Exception:
                pass

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


def main():
    root = tempfile.mkdtemp(prefix="gesta-resume-")
    repo = os.path.join(root, "repo")
    clone = os.path.join(root, "clone")
    os.makedirs(repo)
    server = None
    proxy = None
    try:
        subprocess.run([GESTA, "init"], cwd=repo, check=True, capture_output=True)
        rng = random.Random(7)
        for i in range(400):
            with open(os.path.join(repo, f"f{i:03}.txt"), "wb") as fh:
                # Incompressible enough that the bundle crosses the 8 MiB part size, so this checks
                # both resume and a second part request.
                fh.write(rng.randbytes(30_000))
        made = subprocess.run(
            [GESTA, "changeset", "create", "base", "--author", "t", "--commit"],
            cwd=repo,
            capture_output=True,
            text=True,
        )
        if made.returncode != 0:
            print("FAIL: setup commit failed\n" + made.stdout + made.stderr)
            return 1

        server_port = free_port()
        proxy_port = free_port()
        server = subprocess.Popen(
            [GESTA, "serve", "--port", str(server_port)],
            cwd=repo,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", server_port), timeout=0.1).close()
                break
            except OSError:
                time.sleep(0.05)
        else:
            print("FAIL: server did not start")
            return 1

        proxy = Proxy(server_port, proxy_port)
        proxy.start()
        time.sleep(0.2)
        cloned = subprocess.run(
            [GESTA, "remote", "clone", f"http://127.0.0.1:{proxy_port}", clone, "--branch", "main"],
            capture_output=True,
            text=True,
        )
        files = (
            len([f for f in os.listdir(clone) if f.endswith(".txt")])
            if os.path.isdir(clone)
            else 0
        )
        resumed = any("offset=" in p for p in proxy.requests)
        parts = [p for p in proxy.requests if "limit=" in p]
        checks = [cloned.returncode == 0, files == 400, resumed and len(parts) >= 2]
        ok = all(checks)
        print(f"  [{'PASS' if checks[0] else 'FAIL'}] clone finishes after a dropped response")
        print(f"  [{'PASS' if checks[1] else 'FAIL'}] every file arrives ({files}/400)")
        print(f"  [{'PASS' if checks[2] else 'FAIL'}] the retry names the bytes already on disk ({len(parts)} part request(s))")
        print(f"{sum(checks)}/3 resume checks pass")
        if not ok:
            print(cloned.stdout[-800:])
            print(cloned.stderr[-800:])
        return 0 if ok else 1
    finally:
        if proxy:
            proxy.close()
        if server:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
