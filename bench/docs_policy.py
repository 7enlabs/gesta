#!/usr/bin/env python3
"""The documentation policy, as a check instead of a paragraph.

Four failures this catches, each of which happened in this repository:

- Plans and studies shipped as tracked markdown and then went stale (`upgrade-plan.md`
  listed gaps that had been closed, `review-corrections.md` kept a review alive after it
  was acted on). Git history is the archive; a plan is not a deliverable.
- Agent instructions grew into prose nobody links: a page can be tracked and never
  reached, which costs tokens in every listing and teaches nothing.
- A rule written twice gets a third copy. The router (`AGENTS.md`) is the only place a
  rule may live; everything else is linked from it or gone.
- A live page keeps citing a document that was deleted. References in backticks and
  markdown links have to name a file that exists; `CHANGELOG.md` is exempt because it
  records what the tree looked like at an earlier release.

Run: python3 bench/docs_policy.py        (exit 0 = the policy holds)
"""

from __future__ import annotations

import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROUTER = "AGENTS.md"
ROUTER_MAX_LINES = 140
ROUTER_MAX_BYTES = 10 * 1024
PAGE_MAX_BYTES = 32 * 1024

# A name is a plan, a study or a snapshot when it says so. These are refused even if
# somebody links them: the archive is git, not the working tree.
FORBIDDEN = [
    (re.compile(r"(^|/)[^/]*plan[^/]*\.md$", re.I), "a plan"),
    (re.compile(r"(^|/)[^/]*roadmap[^/]*\.md$", re.I), "a roadmap"),
    (re.compile(r"(^|/)[^/]*review-corrections[^/]*\.md$", re.I), "a review snapshot"),
    (re.compile(r"(^|/)[^/]*-(study|research)[^/]*\.md$", re.I), "a study"),
]

LINK = re.compile(r"\[[^\]]*\]\(([^)#]+\.md)(?:#[^)]*)?\)")
CHECKBOX = re.compile(r"^\s*[-*]\s+\[ \]\s", re.M)
CODE_PATH = re.compile(r"`(docs/[A-Za-z0-9._/-]+\.md)`")
HISTORICAL = {"CHANGELOG.md"}


def tracked(pattern: str = "*.md") -> list[str]:
    """Tracked markdown, plus untracked files git is not ignoring.

    The untracked half matters locally: a plan written a minute ago is exactly the file this policy
    exists to refuse, and it is not in the index yet. CI sees only the tracked half, which is the
    half that can be committed.
    """
    def ls(*args: str) -> list[str]:
        out = subprocess.run(
            ["git", "-C", ROOT, "ls-files", "-z", *args, pattern],
            capture_output=True,
            check=True,
        ).stdout
        return [p.decode("utf-8", "replace") for p in out.split(b"\0") if p]

    return sorted(set(ls()) | set(ls("--others", "--exclude-standard")))


def main() -> int:
    problems: list[str] = []
    files = tracked()
    md = [f for f in files if f.endswith(".md")]

    for path in md:
        for pattern, what in FORBIDDEN:
            if pattern.search(path):
                problems.append(f"{path} is {what}; git history is the archive")

    router = os.path.join(ROOT, ROUTER)
    if not os.path.exists(router):
        problems.append(f"{ROUTER} is missing; it is the only file the agent reads first")
        router_text = ""
    else:
        router_text = open(router, encoding="utf-8").read()
        lines = router_text.count("\n") + 1
        size = len(router_text.encode("utf-8"))
        if lines > ROUTER_MAX_LINES:
            problems.append(f"{ROUTER} is {lines} lines, over the {ROUTER_MAX_LINES}-line budget")
        if size > ROUTER_MAX_BYTES:
            problems.append(f"{ROUTER} is {size} bytes, over the {ROUTER_MAX_BYTES}-byte budget")

    # A router may cite a path in a code span rather than as a link; both are a route.
    targets = set(LINK.findall(router_text)) | set(CODE_PATH.findall(router_text))
    linked = {os.path.normpath(os.path.join(os.path.dirname(ROUTER), m)) for m in targets}
    for path in md:
        if path == ROUTER or not path.startswith("docs/"):
            continue
        if os.path.normpath(path) not in linked:
            problems.append(f"{path} is tracked but {ROUTER} does not link it; delete it or link it")
    for target in sorted(linked):
        if target.endswith(".md") and not os.path.exists(os.path.join(ROOT, target)):
            problems.append(f"{ROUTER} links {target}, which does not exist")

    for path in md:
        text = open(os.path.join(ROOT, path), encoding="utf-8", errors="replace").read()
        if CHECKBOX.search(text):
            problems.append(f"{path} carries an unchecked checkbox; a plan belongs in the issue tracker")
        if path not in HISTORICAL:
            for ref in sorted(set(CODE_PATH.findall(text))):
                if not os.path.exists(os.path.join(ROOT, os.path.normpath(ref))):
                    problems.append(f"{path} cites {ref}, which does not exist")
            for ref in sorted(set(LINK.findall(text))):
                if ref.startswith(("http://", "https://")):
                    continue
                target = os.path.normpath(os.path.join(os.path.dirname(path), ref))
                if not os.path.exists(os.path.join(ROOT, target)):
                    problems.append(f"{path} links to {target}, which does not exist")
        size = len(text.encode("utf-8"))
        if path.startswith("docs/") and path != "docs/decisions.md" and size > PAGE_MAX_BYTES:
            problems.append(f"{path} is {size} bytes, over the {PAGE_MAX_BYTES}-byte page budget")

    if problems:
        print("FAIL: the documentation policy does not hold")
        for p in problems:
            print(f"  - {p}")
        return 1
    linked_docs = sorted(p for p in linked if p.startswith("docs/"))
    print(f"PASS: {len(md)} markdown files, {len(linked_docs)} docs reachable from {ROUTER}, no plans tracked")
    return 0


if __name__ == "__main__":
    sys.exit(main())
