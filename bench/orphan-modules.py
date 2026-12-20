#!/usr/bin/env python3
"""Every Rust file under src/ must be reachable from a `mod` declaration.

A file nothing declares is not a module: the compiler never sees it, its tests never run, and the
only sign is that a name somebody expected to exist does not. The check reads `mod` lines rather
than asking cargo, because the question is about the source tree, not the built crate.
"""
import re, sys
from pathlib import Path

root = Path(sys.argv[1] if len(sys.argv) > 1 else ".")
mod_re = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z0-9_]+)\s*(?:;|\{)", re.M)
declared = set()
for f in root.rglob("*.rs"):
    try:
        declared |= set(mod_re.findall(f.read_text(encoding="utf-8", errors="replace")))
    except OSError:
        continue
missing = []
for f in sorted(root.rglob("*.rs")):
    stem = f.stem
    if stem in ("main", "lib", "mod"):
        continue
    if stem not in declared:
        missing.append(str(f.relative_to(root)))
if missing:
    print("these files are not declared by any `mod`, so nothing builds or tests them:")
    for m in missing:
        print("  " + m)
    sys.exit(1)
print(f"every file under {root} is declared ({len(declared)} module names)")
