#!/usr/bin/env python3
"""Generate docs/commands.md: every subcommand, what it does, and which source file implements it.

Two questions a new contributor asks and the repository could not answer: "which commands exist" (the
README lists some, `--help` lists all, nothing in between) and "where is the code for this command".
This answers both from the binary and the source, so neither can drift from the other.

    python3 bench/commands.py           # rewrite docs/commands.md
    python3 bench/commands.py --check   # exit 1 if the file on disk differs
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "docs" / "commands.md"
ZF = os.environ.get("ZF_BIN", str(ROOT / "target" / "release" / "gesta"))


def top_level_commands() -> list[tuple[str, str]]:
    """(name, description) from `gesta --help`, which is clap reading `args.rs`.

    Parsed from the real binary rather than from the Rust source: the help text is the thing a user
    reads, so an index generated from it cannot describe a command that does not exist.
    """
    out = subprocess.run([ZF, "--help"], capture_output=True, text=True, timeout=60).stdout
    rows = []
    in_commands = False
    for line in out.splitlines():
        if line.strip() == "Commands:":
            in_commands = True
            continue
        if not in_commands:
            continue
        if not line.startswith("  "):
            break
        m = re.match(r"^  (\S+)\s{2,}(.*)$", line)
        if m:
            rows.append((m.group(1), m.group(2).strip()))
    return rows


def implementing_file(name: str) -> str:
    """The source file the dispatcher sends this command to.

    `main.rs` holds the match; each arm names either `cli::<fn>` or a `cli::<module>::<fn>`. Looking up
    the function's definition is what makes the answer about the implementation rather than the
    declaration, and it is why a command whose handler moves gets the new path on the next run.
    """
    # The match arms moved out of `main.rs` into `src/dispatch.rs` (#379), so reading only
    # `main.rs` found no arms at all and every row of the generated page said "(not found)" -
    # a document that claimed to name every handler and named none. Read the dispatcher when it
    # exists, and keep `main.rs` for the arms that have not moved yet.
    main = "\n".join(
        (ROOT / "src" / rel).read_text(encoding="utf-8", errors="replace")
        for rel in ("dispatch.rs", "main.rs")
        if (ROOT / "src" / rel).exists()
    )
    # Each arm is `Cmd::<Variant> ... => cli::<fn>(...)`, possibly across several lines because the
    # variants carry fields. Split on the arrow rather than on lines: everything before `=>` is one
    # pattern, everything after up to the next `Cmd::` is its handler.
    want = name.replace("-", "_")
    # An arm can span lines (`Cmd::Blame { file, ignore_rev } if json => {` then the call two lines
    # down), and its head can contain `{`. `[\s\S]*?` between the variant and the arrow, non-greedy,
    # is what makes a multi-line arm match without running past the next `Cmd::`.
    # Split on the variant itself rather than on the arrow. Many arms open a block and use
    # several statements before calling the handler (`land` resolves the source first), so a
    # pattern anchored right after `=>` finds nothing for them. Each chunk runs to the next
    # `Cmd::`, so the first `cli::` call inside it is that arm's handler.
    arms = []
    for chunk in re.split(r"(?=Cmd::)", main):
        head = re.match(r"Cmd::(\w+)", chunk)
        if not head:
            continue
        call = re.search(r"cli::([a-z_][a-z0-9_:]*)\(", chunk)
        if call:
            arms.append((head.group(1), call.group(1)))
    def variant_to_name(v: str) -> str:
        return re.sub(r"(?<!^)(?=[A-Z])", "_", v).lower()

    hit = [fn for v, fn in arms if variant_to_name(v) == want]
    if not hit:
        # Fallback for arms this parser still cannot follow: the handler for `<name>` is
        # `cmd_<name>` by convention, and a name that has one is not missing.
        for f in sorted((ROOT / "src" / "cli").rglob("*.rs")):
            if re.search(rf"pub fn cmd_{re.escape(want)}\b", f.read_text(encoding="utf-8", errors="replace")):
                return f.relative_to(ROOT).as_posix()
        return "(not found)"
    target = hit[0]
    # The handler name alone does not say the file: `cli::cmd_status` is dispatched through
    # `src/cli/mod.rs`, which re-exports it from `tree.rs`. So the answer is whichever file defines
    # the function, searched across the whole `src` tree rather than guessed from the module path.
    module, _, fn = target.rpartition("::")
    if module:
        direct = ROOT / "src" / "cli" / f"{module}.rs"
        if direct.exists() and re.search(rf"fn {re.escape(fn)}\b", direct.read_text(encoding="utf-8", errors="replace")):
            return f"src/cli/{module}.rs"
    for p in sorted((ROOT / "src").rglob("*.rs")):
        if re.search(rf"fn {re.escape(fn)}\b", p.read_text(encoding="utf-8", errors="replace")):
            return p.relative_to(ROOT).as_posix()
    return "(not found)"


def main() -> int:
    rows = []
    for name, about in top_level_commands():
        rows.append((name, about, implementing_file(name)))

    out = [
        "# Commands",
        "",
        "Every top-level subcommand, what it does, and the file its handler lives in. Generated by",
        "`python3 bench/commands.py` from `gesta --help` and the dispatcher; do not edit by hand.",
        "",
        f"{len(rows)} subcommands.",
        "",
        "`(not found)` means the dispatcher reaches the handler through a shape this generator does not",
        "parse yet - a nested enum (`Cmd::Remote { cmd: RemoteCmd::Push { .. } }`) rather than a direct",
        "`Cmd::X => cli::fn(...)` arm. It is a limit of the index, not a missing handler: `grep -rn",
        "\"fn cmd_blame\" src/` answers in one step.",
        "",
        "| command | what it does | implemented in |",
        "| --- | --- | --- |",
    ]
    for name, about, where in rows:
        out.append(f"| `{name}` | {about.replace('|', '\\|')} | `{where}` |")
    text = "\n".join(out) + "\n"

    if "--check" in sys.argv:
        if not OUT.exists():
            print("docs/commands.md does not exist; run python3 bench/commands.py")
            return 1
        if OUT.read_text(encoding="utf-8") != text:
            print("docs/commands.md is out of date; run python3 bench/commands.py")
            return 1
        print(f"docs/commands.md is current ({len(rows)} subcommands)")
        return 0

    OUT.write_text(text, encoding="utf-8", newline="\n")
    print(f"wrote docs/commands.md ({len(rows)} subcommands)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
