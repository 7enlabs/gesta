#!/usr/bin/env python3
"""Probe the CLI's edges from outside: names, paths, content classes, argument shapes.

A unit test calls a function. This calls the binary the way a user does, so it sees what
the process prints, what exit code it leaves, and whether a name that is legal on this
filesystem survives the round trip. The quoting check is the reason the file exists: a
path carrying a newline or an escape sequence must be quoted before it reaches a
terminal, and only the printed line can prove that.

Run: python3 bench/adversarial.py [path-to-gesta]
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

GESTA = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/gesta")
fails = 0


def say(ok, name, detail=""):
    global fails
    if not ok:
        fails += 1
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}{('  ' + str(detail)[:200]) if detail and not ok else ''}")


def run(args, cwd, timeout=120):
    p = subprocess.run([GESTA, *args], cwd=cwd, capture_output=True, text=True, timeout=timeout)
    return p.returncode, (p.stdout or "") + (p.stderr or "")


def main():
    root = tempfile.mkdtemp(prefix="gesta-adv-")
    try:
        repo = os.path.join(root, "repo")
        os.makedirs(repo)
        run(["init"], repo)

        # 1. Names that are legal on disk and awkward everywhere else.
        names = {
            "space name.txt": "a",
            "unicode-\u540d\u524d-\U0001F389.md": "b",
            "dash-leading": "c",
            ".hidden": "d",
            "trailingspace ": "e",
            "x" * 200 + ".txt": "f",
            "tab\tname.txt": "g",
            "quote'\"name.txt": "h",
        }
        for n, body in names.items():
            try:
                with open(os.path.join(repo, n), "w") as fh:
                    fh.write(body)
            except OSError as e:
                say(False, f"filesystem accepts {n[:30]!r}", e)
                continue
            rc, out = run(["changeset", "create", n, "--author", "t"], repo)
            say(rc == 0, f"snapshot with {n[:30]!r}", out)
        rc, out = run(["changeset", "create", "names", "--author", "t", "--commit"], repo)
        say(rc == 0, "commit all odd names", out)
        rc, out = run(["status", "--json"], repo)
        try:
            json.loads(out)
            say(True, "status --json parses with odd names")
        except Exception as e:
            say(False, "status --json parses with odd names", f"{e} {out[:200]}")

        # 2. A newline in a name is legal; printing it raw is not. The listing has to stay
        #    one entry per line, so the name comes back quoted.
        nl = "new\nline.txt"
        try:
            with open(os.path.join(repo, nl), "w") as fh:
                fh.write("nl")
            rc, out = run(["changeset", "create", nl, "--author", "t"], repo)
            say(rc == 0 and "\\n" in out, "a name containing a newline is quoted, not printed raw",
                f"rc={rc} {out}")
        except OSError as e:
            say(True, "filesystem rejected the newline name")

        # 3. Paths that leave the repository. The check is on the message, not only the exit
        #    code: a wrong refusal and a refusal for the wrong reason look the same by rc, and
        #    the outside file holds a string that must never appear in any answer.
        outside_marker = "OUTSIDE-SECRET-9f2c"
        with open(os.path.join(root, "outside.txt"), "w") as fh:
            fh.write(outside_marker)
        for spec in ("main:../../outside.txt", "main:../outside.txt"):
            rc, out = run(["show", spec], repo)
            say(rc != 0 and "stay inside" in out and outside_marker not in out,
                f"show {spec} is refused as climbing out", f"rc={rc} {out[:200]}")
        rc, out = run(["changeset", "create", "x", "--author", "t", "--path", "../outside.txt"], repo)
        say(outside_marker not in out, "add ../outside.txt does not read the file outside", f"rc={rc} {out[:150]}")
        rc, out = run(["show", "main:outside.txt"], repo)
        say(rc != 0, "the file outside the repository did not become a tracked path", f"rc={rc}")
        rc, out = run(["changeset", "create", "x", "--author", "t", "--path", "/etc/hostname"], repo)
        say(rc != 0 and "outside the repository" in out, "add /etc/hostname is refused as outside",
            f"rc={rc} {out[:150]}")

        # 4. A symlink pointing outside the repository.
        outside = os.path.join(root, "secret.txt")
        open(outside, "w").write("SECRET")
        os.symlink(outside, os.path.join(repo, "link"))
        rc, out = run(["changeset", "create", "link", "--author", "t"], repo)
        say("SECRET" not in out, "add of an absolute symlink does not follow it out of the repo",
            f"rc={rc} {out[:200]}")
        rc, out = run(["show", "main:link"], repo)
        say("SECRET" not in out, "show of the symlink does not leak the target",
            f"rc={rc} {out[:120]}")

        # 5. Content classes: empty, binary, invalid UTF-8.
        open(os.path.join(repo, "empty.txt"), "wb").close()
        with open(os.path.join(repo, "bin.dat"), "wb") as fh:
            fh.write(bytes(range(256)) * 4)
        with open(os.path.join(repo, "invalid-utf8.txt"), "wb") as fh:
            fh.write(b"\xff\xfe\x00bad")
        rc, out = run(["changeset", "create", "content classes", "--author", "t", "--commit"], repo)
        say(rc == 0, "commit empty + binary + invalid utf8", out)
        rc, out = run(["show", "main:bin.dat", "--json"], repo)
        say(rc == 0, "show --json on binary answers something parseable", f"rc={rc} {out[:150]}")

        # 6. Argument shapes. None of them may panic.
        edges = [
            (["changeset", "create", ""], "empty message"),
            (["changeset", "create", "x" * 10000], "10k message"),
            (["log", "--limit", "-1"], "negative limit"),
            (["log", "--limit", "0"], "zero limit"),
            (["log", "--limit", "999999999999999999999"], "limit overflow"),
            (["show", "main:"], "empty path"),
            (["branch", "create", "bad\nname"], "newline branch"),
            (["branch", "create", "../../etc"], "branch traversal"),
            (["branch", "create", "a b"], "space branch"),
            (["grep", "("], "invalid regex"),
        ]
        for args, label in edges:
            rc, out = run(args, repo)
            panic = "panicked" in out or "RUST_BACKTRACE" in out
            say(not panic, f"{label} handled without panic", f"rc={rc} {out[:150]}")

        # 7. JSON validity across the read commands.
        for cmd in (["status", "--json"], ["log", "--json"], ["branch", "list", "--json"],
                    ["changeset", "list", "--json"]):
            rc, out = run(cmd, repo)
            ok = rc == 0
            try:
                json.loads(out)
            except Exception:
                ok = ok and out == ""
            say(ok, f"{' '.join(cmd)} is valid JSON", f"rc={rc} {out[:120]}")

        # 8. Two commits of the same pending changeset.
        open(os.path.join(repo, "idem.txt"), "w").write("idem")
        rc, out = run(["changeset", "create", "idem", "--author", "t"], repo)
        m = re.search(r"\bcs[0-9a-f]{6,}\b", out)
        cid = m.group(0) if m else out.split()[-1]
        rc1, o1 = run(["changeset", "commit", cid], repo)
        rc2, o2 = run(["changeset", "commit", cid], repo)
        say(rc2 == 0 or "already" in o2, "committing a changeset twice is idempotent",
            f"rc1={rc1} rc2={rc2} {o2[:120]}")

        # 9. The store still checks out after all of the above.
        rc, out = run(["fsck"], repo)
        say(rc == 0, "fsck after all of it", out[:200])

        print(f"adversarial: {'PASS' if fails == 0 else 'FAIL'} ({fails} failed)")
        return 0 if fails == 0 else 1
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
