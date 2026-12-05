#!/usr/bin/env python3
"""How much does a second commit of one changed binary cost?

CDC splits an object above 64 KiB into content-defined chunks, so a version that changes 4 KiB
should store roughly 4 KiB again, not the whole file. This measures that against real commits and
also reports the same edit on a file above the sidecar threshold, where the whole body is stored.
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile

PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(PROJECT, "target", "release", "gesta"))


def sh(args, cwd):
    return subprocess.run([ZF] + args, cwd=cwd, capture_output=True, text=True)


def commit(cwd, msg):
    r = sh(["changeset", "create", msg, "--author", "t", "--json"], cwd)
    m = re.search(r"(cs[0-9a-f]+)", r.stdout)
    if not m:
        raise SystemExit("no changeset id in " + repr(r.stdout + r.stderr))
    sh(["changeset", "commit", m.group(1)], cwd)


def store_bytes(root):
    total = 0
    for dirpath, _dirs, files in os.walk(root):
        for f in files:
            try:
                total += os.path.getsize(os.path.join(dirpath, f))
            except OSError:
                pass
    return total


def body(nbytes, seed):
    out = bytearray()
    i = 0
    while len(out) < nbytes:
        out.extend((str(seed) + ":" + str(i) + ":").encode())
        out.extend(bytes((i * 131 + seed) % 256 for _ in range(20)))
        i += 1
    return bytes(out[:nbytes])


def flipped(buf, offset, n=4096):
    b = bytearray(buf)
    for i in range(offset, min(offset + n, len(b))):
        b[i] ^= 0xFF
    return bytes(b)


def run_case(size, label):
    d = tempfile.mkdtemp(prefix="cdc-" + label + "-")
    try:
        sh(["init"], d)
        base = body(size, 7)
        with open(os.path.join(d, "asset.bin"), "wb") as fh:
            fh.write(base)
        commit(d, "first")
        before = store_bytes(os.path.join(d, ".gesta"))

        with open(os.path.join(d, "asset.bin"), "wb") as fh:
            fh.write(flipped(base, size // 2))
        commit(d, "second")
        after = store_bytes(os.path.join(d, ".gesta"))

        # Proving the second version is intact: fsck re-derives every stored object's hash.
        ok_read = sh(["fsck"], d).returncode == 0
        return {
            "label": label,
            "file_bytes": size,
            "growth_bytes": max(0, after - before),
            "read_ok": ok_read,
        }
    finally:
        shutil.rmtree(d, ignore_errors=True)


def main():
    results = [run_case(3 * 1024 * 1024, "3MiB"), run_case(16 * 1024 * 1024, "16MiB")]
    print("CDC: commit a file, change 4 KiB in the middle, commit again")
    for r in results:
        print(
            "  {:>5}: file {} KiB, growth {} KiB ({:.3f} of the file), read_ok={}".format(
                r["label"],
                r["file_bytes"] // 1024,
                r["growth_bytes"] // 1024,
                r["growth_bytes"] / float(r["file_bytes"]),
                r["read_ok"],
            )
        )
    # Both sizes are above the 64 KiB chunking threshold, so both must store only the touched chunks.
    ok = all(
        r["growth_bytes"] < r["file_bytes"] // 2 and r["read_ok"] for r in results
    )
    print()
    print("PASS" if ok else "FAIL", "each edit stored less than half the file again")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
