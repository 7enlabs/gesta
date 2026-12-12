#!/usr/bin/env bash
# Rule: plans and studies live in issues, not in docs/. Two checks, each able to fail.
# Why: docs/ carried upgrade-plan.md (30 KB), roadmap.md (17 KB), mcpfs-study.md (12 KB),
# scion.md (12 KB), a competitor study (6 KB) and review-corrections.md (7 KB); the roadmap's
# seven phases were all landed and the rest was unstarted work nobody could see from the code.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
fail=0

plans=$(git ls-files 'docs/*' | grep -E 'upgrade-plan\.md$|roadmap\.md$|-study\.md$|competitor-research\.md$|review-corrections\.md$' || true)
if [ -n "$plans" ]; then
  echo "error: plan or study documents are tracked; put the work in an issue"
  echo "$plans"
  fail=1
fi

if ! python3 - <<'PY'
import os, re, subprocess, sys
files = [f for f in subprocess.run(["git", "ls-files"], capture_output=True, text=True).stdout.split()
         if f.endswith(".md")]
bad = []
for f in files:
    base = os.path.dirname(f)
    for line in open(f, encoding="utf-8", errors="replace"):
        for target in re.findall(r"\]\(([^)\s]+)", line):
            if target.startswith(("http://", "https://", "#", "mailto:")):
                continue
            path = target.split("#")[0]
            if path and not os.path.exists(os.path.normpath(os.path.join(base, path))):
                bad.append(f"{f}: {target}")
if bad:
    print("error: markdown link does not resolve")
    print("\n".join(bad[:40]))
    sys.exit(1)
PY
then
  fail=1
fi

[ "$fail" -eq 0 ] && echo "ok: docs"
exit "$fail"
