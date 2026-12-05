#!/usr/bin/env python3
"""Does a local clone share a large object's bytes instead of copying them?

A clone copies the database and hardlinks the store's content-addressed files. Large bodies used to
live in `chunks` rows, so the copy duplicated every byte: a 64 MB binary came out as 136 MB. This
makes a 32 MB incompressible binary, clones locally, and measures the unique bytes of both trees
(`du` counts a hardlinked inode once across all arguments) against the source. A clone that shares
the chunk files is about 1x; one that copies them is about 2x.

Run: python3 bench/clone_dedup.py
"""
import os
import shutil
import subprocess
import sys
import tempfile

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))
SIZE = 32 * 1024 * 1024


def du(args):
    out = subprocess.run(["du", "-sb"] + args, capture_output=True, text=True)
    return int(out.stdout.split()[0]) if out.returncode == 0 and out.stdout else 0


def main():
    root = tempfile.mkdtemp(prefix="clone-dedup-")
    src = os.path.join(root, "src")
    dst = os.path.join(root, "dst")
    try:
        os.makedirs(src)
        subprocess.run([ZF, "init"], cwd=src, check=True, capture_output=True)
        seed = 123456789
        body = bytearray()
        while len(body) < SIZE:
            seed = (seed * 1103515245 + 12345) & 0x7FFFFFFF
            body.append((seed >> 16) & 0xFF)
        with open(os.path.join(src, "big.bin"), "wb") as fh:
            fh.write(body)
        made = subprocess.run(
            [ZF, "changeset", "create", "big", "--author", "t", "--json"],
            cwd=src, capture_output=True, text=True,
        ).stdout
        import re
        m = re.search(r"(cs[0-9a-f]+)", made)
        if not m:
            print("FAIL: could not create a changeset")
            return 1
        subprocess.run([ZF, "changeset", "commit", m.group(1)], cwd=src, check=True, capture_output=True)

        subprocess.run([ZF, "remote", "clone", src, dst], check=True, capture_output=True)
        src_bytes = du([os.path.join(src, ".gesta")])
        combined = du([os.path.join(src, ".gesta"), os.path.join(dst, ".gesta")])
        dst_db = os.path.getsize(os.path.join(dst, ".gesta", "gesta.db"))
        got = subprocess.run([ZF, "show", "big.bin"], cwd=dst, capture_output=True)
        ratio = combined / src_bytes if src_bytes else 0

        print(f"  source .gesta:   {src_bytes / 1048576:.1f} MiB")
        print(f"  both, unique:    {combined / 1048576:.1f} MiB ({ratio:.2f}x)")
        print(f"  clone database:  {dst_db / 1048576:.2f} MiB")
        ok = (
            ratio < 1.2
            and dst_db < 2 * 1024 * 1024
            and got.returncode == 0
            and len(got.stdout) == SIZE
        )
        print()
        print("PASS" if ok else "FAIL", "the local clone shares the chunk files")
        return 0 if ok else 1
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
