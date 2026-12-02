#!/usr/bin/env python3
"""One step name selects one block, and the gate refuses to run when a name is used twice.

A step name is a command line selector. Two blocks sharing one name means `gate.py tags` runs both while
the listing reports fewer names than there is work, and one of the pair was a narrower copy of the other
that ran the same 400 second bench for an answer already asserted below it.

    tags          "a tag stores a changeset id" and "a tag cannot move silently"
    lfs           the lock calls, and the pointer plus batch endpoint
    forge-push    forge_push.py twice, the first asserting less with a shorter timeout

The guard reads the gate's own source before the first step runs: a check that fires after the second
block has executed has already spent the first block's minutes.

Run: python3 bench/step_names.py
"""

import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GATE = os.path.join(ROOT, "bench", "gate.py")
failures = []


def note(ok, what, detail=""):
    print(f"  [{'ok' if ok else 'FAIL'}] {what}" + (f"  {detail}" if detail else ""))
    if not ok:
        failures.append(what)


def load_gate():
    spec = importlib.util.spec_from_file_location("gesta_gate", GATE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    text = open(GATE, encoding="utf-8").read()
    note(text.count('want("') > 100, "the gate has many steps", str(text.count('want("')))
    note("_twice = step_names_used_twice(" in text, "and asks the guard before running anything")

    gate = load_gate()
    twice = gate.step_names_used_twice(GATE)
    note(not twice, "no name is used twice", str(twice) if twice else "none")

    d = tempfile.mkdtemp(prefix="gesta-step-names-")
    try:
        doctored = os.path.join(d, "gate.py")
        line = '    if want("lfs-locks"):'
        body = text.replace(line, line + chr(10) + "        pass" + chr(10) + line, 1)
        with open(doctored, "w", encoding="utf-8") as fh:
            fh.write(body)
        found = gate.step_names_used_twice(doctored)
        note("lfs-locks" in found and len(found["lfs-locks"]) == 2,
             "a name used twice is found, with both line numbers", str(found.get("lfs-locks")))

        r = subprocess.run([sys.executable, doctored, "lfs-locks"], capture_output=True, text=True,
                           env=dict(os.environ, GESTA_GATE_NESTED="1"), timeout=120)
        note(r.returncode == 2, "and the run stops with a refusal, not a warning", f"rc {r.returncode}")
        note("is used 2 times" in r.stdout, "naming the step and where",
             (r.stdout.strip().splitlines()[0][:70] if r.stdout.strip() else "") or ("stderr: " + r.stderr.strip()[:140]))
        note("[PASS]" not in r.stdout and "[FAIL]" not in r.stdout,
             "before any check has run")
    finally:
        shutil.rmtree(d, ignore_errors=True)

    print(chr(10) + (f"{len(failures)} failed" if failures else "one name, one block"))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
