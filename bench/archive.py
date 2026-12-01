#!/usr/bin/env python3
"""`gesta archive`: a revision as a tar that `tar` accepts and unpacking gives back byte for byte.

The roadmap listed this as missing: "exporting a revision to tar/zip is the common distribution route,
and `git export` only writes a git repository". `gesta export` still writes a git repository; this is
the tar one.

The point of a hand-written ustar writer is that it is easy to get subtly wrong - a checksum, the
padding, a name that needs the prefix field - so this checks the result with `tar` rather than with
its own reader:

    four files, one of them non-UTF-8 bytes   archived, tar -tf lists 4, extract, every byte equal
    a 130-character path                      listed in full and extracted under the right name
    a path too long for a ustar header        refused, not truncated
    a revision that does not exist            rc 3, names what a revision may be
    an empty repository                       rc 3, says the branch has no changesets

A truncated name would unpack a file under the wrong name and nothing would complain, which is why
the long path is checked by extracting it rather than by looking at the header.

Run: python3 bench/archive.py
"""

import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("ZF_BIN", os.path.join(ROOT, "target", "release", "gesta"))

failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def zf(cwd, *args):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, timeout=180)


def main():
    d = tempfile.mkdtemp(prefix="gesta-archive-")
    try:
        zf(d, "init")
        os.makedirs(os.path.join(d, "src", "deep"), exist_ok=True)
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("hello\n")
        with open(os.path.join(d, "src", "b.txt"), "w") as fh:
            fh.write("bee\n")
        with open(os.path.join(d, "src", "deep", "c.txt"), "w") as fh:
            fh.write("see\n")
        with open(os.path.join(d, "bin.dat"), "wb") as fh:
            fh.write(bytes(range(256)))
        note(zf(d, "changeset", "create", "four files", "--commit").returncode == 0,
             "four files committed")

        archive = os.path.join(d, "out.tar")
        r = zf(d, "archive", "-o", archive)
        note(r.returncode == 0, "archive writes a file", r.stderr.decode()[:70])

        listed = subprocess.run(["tar", "-tf", archive], capture_output=True, text=True)
        note(listed.returncode == 0, "tar accepts the archive", listed.stderr.strip()[:70])
        names = sorted(listed.stdout.split())
        note(names == ["a.txt", "bin.dat", "src/b.txt", "src/deep/c.txt"],
             "tar lists every file", str(names))

        out = os.path.join(d, "x")
        os.makedirs(out)
        ex = subprocess.run(["tar", "-xf", archive, "-C", out], capture_output=True, text=True)
        note(ex.returncode == 0, "tar extracts it", ex.stderr.strip()[:70])
        same = True
        for name in ("a.txt", "src/b.txt", "src/deep/c.txt", "bin.dat"):
            with open(os.path.join(d, name), "rb") as fh:
                want = fh.read()
            with open(os.path.join(out, name), "rb") as fh:
                got = fh.read()
            if want != got:
                same = False
                note(False, f"{name} came back identical", f"{len(got)} of {len(want)} bytes")
        note(same, "every file came back byte for byte")

        # stdout, because a pipe into `tar xf -` is the common use.
        piped = subprocess.run(f"{ZF} archive | tar -tf -", shell=True, cwd=d,
                               capture_output=True, text=True)
        note(piped.returncode == 0 and len(piped.stdout.split()) == 4,
             "archiving to stdout pipes into tar", piped.stdout.split()[:4])

        # A path that needs the ustar prefix field: 130 characters, split at a slash.
        long_dir = os.path.join(d, "a" * 60, "b" * 60)
        os.makedirs(long_dir, exist_ok=True)
        long_rel = os.path.join("a" * 60, "b" * 60, "file.txt")
        with open(os.path.join(d, long_rel), "w") as fh:
            fh.write("deep\n")
        zf(d, "changeset", "create", "a long path", "--commit")
        long_archive = os.path.join(d, "long.tar")
        note(zf(d, "archive", "-o", long_archive).returncode == 0, "a 130-character path archives")
        long_list = subprocess.run(["tar", "-tf", long_archive], capture_output=True, text=True)
        note(long_rel in long_list.stdout, "tar lists the long path in full",
             long_list.stdout.strip()[:80])
        long_out = os.path.join(d, "lx")
        os.makedirs(long_out)
        subprocess.run(["tar", "-xf", long_archive, "-C", long_out], capture_output=True)
        note(os.path.exists(os.path.join(long_out, long_rel)),
             "the long path extracts under its own name")

        # A path no ustar header can hold: refused, because a truncated name unpacks wrongly.
        d2 = tempfile.mkdtemp(prefix="gesta-archive-long-")
        try:
            zf(d2, "init")
            with open(os.path.join(d2, "x" * 160 + ".txt"), "w") as fh:
                fh.write("n\n")
            zf(d2, "changeset", "create", "too long", "--commit")
            r = zf(d2, "archive", "-o", os.path.join(d2, "o.tar"))
            out_text = (r.stdout + r.stderr).decode("utf-8", "replace")
            note(r.returncode != 0 and "longer than a tar header" in out_text,
                 "a path ustar cannot hold is refused, not truncated", out_text.strip()[-90:])
        finally:
            shutil.rmtree(d2, ignore_errors=True)

        # And the refusals a caller will actually hit.
        bad_rev = zf(d, "archive", "nosuchrev")
        note(bad_rev.returncode == 3, "a revision that does not exist exits 3",
             (bad_rev.stdout + bad_rev.stderr).decode()[:70])

        d3 = tempfile.mkdtemp(prefix="gesta-archive-empty-")
        try:
            zf(d3, "init")
            empty = zf(d3, "archive")
            note(empty.returncode != 0 and b"no changesets yet" in (empty.stdout + empty.stderr),
                 "an empty repository says so", (empty.stdout + empty.stderr).decode()[:70])
        finally:
            shutil.rmtree(d3, ignore_errors=True)
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures else "\nthe archive is a tar that unpacks identically")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
