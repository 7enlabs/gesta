"""A replica follows an origin and serves a plain clone.

The read-only half of replication. `docs/operations.md` says high availability is out of scope because
active-active writers would need a different storage model; this measures the part that does not need
one - one origin, read replicas behind it - and pins the two defects that writing it exposed.

  * the bundle temp file was named after the branch, so a tracking ref `origin/main` produced
    `/tmp/gesta-bundle-<pid>-origin/main`, whose parent does not exist; the download failed with
    `cannot open bundle output: No such file or directory`
  * a replica published only the tracking ref, so `/v1/branches` answered `main<TAB>-` beside
    `origin/main` and a plain clone picked the empty one - a replica that is not a drop-in

Run with `python3 bench/replicate.py`.
"""

import os
import shutil
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _root import bench_root  # noqa: E402

ROOT = bench_root("gesta_replicate")
GESTA = os.environ.get("GESTA_BIN", "/work/gesta/target/release/gesta")

_failures = []


def record(name, ok, detail=""):
    if not ok:
        _failures.append(name)
    print(f"  [{'ok' if ok else 'FAIL'}] {name}" + (f"  {detail}" if detail and not ok else ""))


def run(*args, cwd=None):
    p = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, timeout=300)
    return p.returncode, (p.stdout + p.stderr).strip()


def serve(cwd, port):
    proc = subprocess.Popen(
        [GESTA, "serve", "--bind", "127.0.0.1", "--port", str(port)],
        cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    for _ in range(100):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/ready", timeout=2) as r:
                if r.status == 200:
                    return proc, True
        except Exception:
            time.sleep(0.1)
    return proc, False


def branches(port):
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/branches", timeout=5) as r:
        return r.read().decode()


def main():
    if not os.path.exists(GESTA):
        sys.exit(f"binary not found: {GESTA}")
    shutil.rmtree(ROOT, ignore_errors=True)
    origin = os.path.join(ROOT, "origin")
    replica = os.path.join(ROOT, "replica")
    third = os.path.join(ROOT, "third")
    for d in (origin, replica):
        os.makedirs(d)
        run("init", cwd=d)

    with open(os.path.join(origin, "a.txt"), "w") as fh:
        fh.write("alpha\n")
    run("changeset", "create", "one", cwd=origin)
    run("changeset", "commit", cwd=origin)

    o, o_up = serve(origin, 19601)
    r = None
    try:
        record("origin is up", o_up)
        if not o_up:
            return 1
        run("remote", "add", "origin", "http://127.0.0.1:19601", cwd=replica)

        rc, out = run("remote", "replicate", "origin", "--once", cwd=replica)
        record("one round brings the origin's head", rc == 0 and "is now" in out, out)

        # The defect: a tracking ref with a slash in it became a path.
        rc, out = run("remote", "replicate", "origin", "--once", cwd=replica)
        record("a second round is not a path error", rc == 0 and "cannot open bundle output" not in out, out)

        _rc, body = run("show", "main:a.txt", cwd=replica)
        record("the replica publishes the branch under the name the origin uses", "alpha" in body, body)

        r, r_up = serve(replica, 19602)
        record("the replica is up", r_up)
        if r_up:
            listing = branches(19602)
            main_lines = [l for l in listing.splitlines() if l.startswith("main\t")]
            record("its listing carries a head on main",
                   bool(main_lines) and main_lines[0].split("\t")[1].strip() != "-", listing)

            rc, out = run("remote", "clone", "http://127.0.0.1:19602", third, cwd=ROOT)
            record("a plain clone of the replica works, with no --branch",
                   rc == 0 and "branch main" in out, out)
            record("and the file arrived",
                   os.path.exists(os.path.join(third, "a.txt")),
                   str(os.listdir(third)) if os.path.isdir(third) else "no clone")

            with open(os.path.join(origin, "b.txt"), "w") as fh:
                fh.write("beta\n")
            run("changeset", "create", "two", cwd=origin)
            run("changeset", "commit", cwd=origin)

            rc, out = run("remote", "replicate", "origin", "--once", cwd=replica)
            record("a later round takes the new head", rc == 0 and "is now" in out, out)
            record("the replica reads the new file",
                   "beta" in run("show", "main:b.txt", cwd=replica)[1],
                   run("show", "main:b.txt", cwd=replica)[1])

            rc, out = run("remote", "replicate", "origin", "--once", cwd=replica)
            record("a round with nothing new says unchanged", "unchanged" in out, out)

            # A client cloning the replica a second time sees the head it advanced to.
            fourth = os.path.join(ROOT, "fourth")
            rc, out = run("remote", "clone", "http://127.0.0.1:19602", fourth, cwd=ROOT)
            record("a fresh clone of the replica gets the advanced head",
                   rc == 0 and os.path.exists(os.path.join(fourth, "b.txt")), out)
    finally:
        for proc in (r, o):
            if proc is not None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()

    if _failures:
        print(f"\n{len(_failures)} check(s) failed")
        return 1
    print("\na replica follows an origin and is a drop-in for a clone")
    return 0


if __name__ == "__main__":
    sys.exit(main())
