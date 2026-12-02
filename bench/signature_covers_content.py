#!/usr/bin/env python3
"""A signature over a changeset must cover the files it names, not only the words.

Found while auditing `gesta verify` for the roadmap item "there is no `verify-tag`, and a signature
that cannot be checked is decoration". Tags cannot be signed at all in this build - only changesets -
so the question moved to whether the signature that does exist actually protects anything.

It did not protect the content. Measured on a signed changeset:

    signed, verify rc 0                     content on disk: "SAFE CONTENT"
    new_hash repointed to another valid object
    verify rc 0, same key                   content on disk: "MALWARE CONTENT"

The v2 payload is `id, parent, author, message`. `verify` also checked that the objects hashed to
their names, which says the store is not corrupt and says nothing about *which* objects the changeset
points at. So anyone who could write to `.gesta/gesta.db` - the access a signature exists to detect -
could swap a release's content and keep the signature green.

## The fix

The payload is now v3: the same fields, plus every file the changeset names, ordered by path, encoded
with the same length prefixes so a field holding a newline cannot shift the next one. The signature
itself carries its version (`v3:<hex>`), because without that a v3 signature whose file list was
changed would fail v3 and then **pass v2** in the fallback - silently turning the new check back into
the old one.

Measured after:

    signed, verify rc 0                     content on disk: "SAFE CONTENT"
    new_hash repointed
    verify rc 2  "the message, the author, the parent or the files it names were changed"

## What this bench does not cover

`checkout` does not verify signatures, so a tampered store still writes the tampered bytes to disk.
The signature now detects it; nothing refuses to act on a store that fails its own signature. That is
a separate decision (refuse, or warn) and is not made here.

Run: python3 bench/signature_covers_content.py
"""

import os
import re
import shutil
import sqlite3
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


def run(cwd, *args, env=None):
    return subprocess.run([ZF, *args], cwd=cwd, capture_output=True, text=True, timeout=180,
                          env=env)


def main():
    d = tempfile.mkdtemp(prefix="gesta-sig-")
    try:
        run(d, "init")
        # The key is looked up under $HOME, so HOME points at a disposable directory: a real signing
        # key on the machine running this must never be touched, and a key left over from an earlier
        # run must not decide the result.
        home = os.path.join(d, "home")
        os.makedirs(home, exist_ok=True)
        env = {**os.environ, "HOME": home, "USERPROFILE": home}
        gen = run(d, "key", "generate", env=env)
        note(gen.returncode == 0, "a signing key exists", (gen.stdout + gen.stderr).strip()[:70])

        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("SAFE CONTENT\n")
        created = run(d, "changeset", "create", "release 1.0", env=env)
        ids = re.findall(r"cs[0-9a-f]{12}", created.stdout)
        note(bool(ids), "a changeset was created", created.stdout.strip()[:60])
        if not ids:
            return 1
        cid = ids[-1]

        note(run(d, "changeset", "sign", cid, env=env).returncode == 0, "signing succeeds")
        ok = run(d, "verify", cid, env=env)
        note(ok.returncode == 0, "an untouched changeset verifies", (ok.stdout + ok.stderr)[:80])
        note(run(d, "changeset", "commit", cid, env=env).returncode == 0, "the changeset commits")
        note(run(d, "verify", cid, env=env).returncode == 0, "it still verifies after committing")

        # A second, valid object with different content, made through the tool so it hashes correctly.
        run(d, "branch", "create", "evil", env=env)
        run(d, "branch", "switch", "evil", env=env)
        with open(os.path.join(d, "a.txt"), "w") as fh:
            fh.write("MALWARE CONTENT\n")
        planted = run(d, "changeset", "create", "innocent", "--commit", env=env)
        planted_ids = re.findall(r"cs[0-9a-f]{12}", planted.stdout)
        note(bool(planted_ids), "the attacker's content became a real changeset",
             planted.stdout.strip()[:60])
        if not planted_ids:
            return 1

        db = os.path.join(d, ".gesta", "gesta.db")
        con = sqlite3.connect(db)
        evil = con.execute("SELECT new_hash FROM changeset_files WHERE changeset_id = ?",
                           (planted_ids[-1],)).fetchone()[0]
        original = con.execute("SELECT new_hash FROM changeset_files WHERE changeset_id = ?",
                               (cid,)).fetchone()[0]
        note(evil != original, "the two objects differ", f"{original[:8]} and {evil[:8]}")
        con.execute("UPDATE changeset_files SET new_hash = ? WHERE changeset_id = ?", (evil, cid))
        con.commit()
        con.close()

        attacked = run(d, "verify", cid, env=env)
        text = (attacked.stdout + attacked.stderr).strip()
        note(attacked.returncode != 0, "a signature does not survive its content being replaced",
             text[:90])
        note("files" in text, "the refusal says the files were changed", text[:90])

        # And the message field is still covered, the way it was before this fix.
        con = sqlite3.connect(db)
        con.execute("UPDATE changeset_files SET new_hash = ? WHERE changeset_id = ?", (original, cid))
        con.execute("UPDATE changesets SET message = 'a different message' WHERE id = ?", (cid,))
        con.commit()
        con.close()
        msg = run(d, "verify", cid, env=env)
        note(msg.returncode != 0, "a changed message is still refused",
             (msg.stdout + msg.stderr).strip()[:80])
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(f"\n{len(failures)} failed" if failures
          else "\nsignature verifies the identity and the content of a changeset")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
