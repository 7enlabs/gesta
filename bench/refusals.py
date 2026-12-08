#!/usr/bin/env python3
"""A refusal has to name the thing the caller actually got wrong.

Three messages were wrong in ways that cost the reader a round trip, and each was found by running
the command with a plausible wrong argument rather than by reading the code:

  show nope        in a repository with no changesets, said "no such branch, tag or changeset:
                   main". The reader typed `nope`; the message named `main`, which exists. The
                   name had been read as a path against the current branch, and nothing said so.

  show nope        in a repository with changesets, said "nope does not exist at main", which is
                   true and still leaves the reader guessing whether the branch `nope` is missing
                   or the file `nope` is. Both readings are now spelled out.

  rebase nope      said "no such changeset: nope", but the argument accepts a branch, a tag or a
                   changeset. A reader who mistyped a branch name was told to go looking for a
                   changeset id, and was not told which branches exist.

`changeset commit` also required an id it could have looked up, which turned the shortest possible
session - create one changeset, commit it - into two failed attempts before the right form. With no
id it now commits the only pending changeset, and refuses with the list when there are several,
because choosing silently would commit work the caller did not name.

Run: python3 bench/refusals.py
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

_PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZF = os.environ.get("GESTA_BIN", os.path.join(_PROJECT, "target", "release", "gesta"))

checks = []


def record(name, ok, detail=""):
    checks.append((name, ok))
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}")
    if not ok and detail:
        for line in str(detail).strip().splitlines()[:4]:
            print(f"         {line}")


def sh(args, cwd, timeout=180):
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=timeout)


def commit(repo, body, message):
    with open(os.path.join(repo, "f.txt"), "w") as fh:
        fh.write(body)
    made = sh([ZF, "changeset", "create", message, "--author", "t", "--json"], repo)
    cid = json.loads(made.stdout)["changeset"]
    sh([ZF, "changeset", "commit", cid], repo)
    return cid


def main() -> int:
    if not os.path.exists(ZF):
        print(f"binary not found: {ZF}")
        return 1

    base = tempfile.mkdtemp(prefix="refusals-")
    try:
        empty = os.path.join(base, "empty")
        os.makedirs(empty)
        sh([ZF, "init"], empty)

        full = os.path.join(base, "full")
        os.makedirs(full)
        sh([ZF, "init"], full)
        commit(full, "one\n", "one")

        # An empty repository: the name cannot be a file, because there is no tree at all. The
        # message has to say that rather than blame the branch that does exist.
        r = sh([ZF, "show", "nope"], empty)
        out = r.stdout + r.stderr
        record(
            "show in an empty repository does not blame the branch that exists",
            "no such branch, tag or changeset: main" not in out,
            out,
        )
        record(
            "show in an empty repository says there is nothing to show",
            "has no changesets yet" in out,
            out,
        )
        record("show in an empty repository still fails", r.returncode != 0, f"rc={r.returncode}")

        # A populated repository: the name was read as a path, and the message has to say so
        # while keeping the other reading reachable.
        r = sh([ZF, "show", "nope"], full)
        out = r.stdout + r.stderr
        record("show reads a bare name as a file and says so", "was read as a file" in out, out)
        record(
            "show names the revision form so the other reading is reachable",
            "<revision>:nope" in out,
            out,
        )
        record("show with a bare name still fails", r.returncode != 0, f"rc={r.returncode}")

        # The hint must not be a template the reader has to fill in: `<file>` pasted into a shell
        # is a redirect, so the path they typed is carried into the example instead.
        record(
            "the hint carries the name the reader typed, not a placeholder",
            "<file>" not in out,
            out,
        )

        # A colon means the reader named a revision, so the message has to be about the revision.
        # The first version of this change said "was read as a file" for `show nosuch:a.txt` too,
        # which sends the reader to look at the file when the name before the colon is the
        # problem. The gate's own `errors` step caught it; this check keeps it caught.
        r = sh([ZF, "show", "nosuch:a.txt"], full)
        out = r.stdout + r.stderr
        record(
            "a colon means the revision is what is missing",
            "no such branch, tag or changeset" in out and "was read as a file" not in out,
            out,
        )
        record("the colon form still exits non-zero", r.returncode != 0, f"rc={r.returncode}")

        # rebase accepts a branch, a tag or a changeset, so the refusal has to name all three and
        # list what exists.
        r = sh([ZF, "rebase", "nosuchbranch"], full)
        out = r.stdout + r.stderr
        record(
            "rebase refuses with every form the argument accepts",
            "branch, tag or changeset" in out,
            out,
        )
        record("rebase names the branches that exist", "known branches:" in out, out)
        record("rebase names the argument that was wrong", "nosuchbranch" in out, out)

        # Committing with no id: the one pending case succeeds, and the several case refuses with
        # the ids rather than picking one.
        solo = os.path.join(base, "solo")
        os.makedirs(solo)
        sh([ZF, "init"], solo)
        with open(os.path.join(solo, "f.txt"), "w") as fh:
            fh.write("one\n")
        sh([ZF, "changeset", "create", "one", "--author", "t"], solo)
        r = sh([ZF, "changeset", "commit"], solo)
        record(
            "commit with no id commits the only pending changeset",
            r.returncode == 0 and "committed" in (r.stdout + r.stderr),
            r.stdout + r.stderr,
        )
        logged = sh([ZF, "log"], solo)
        record(
            "the changeset committed that way is in the log",
            "changeset cs" in logged.stdout,
            logged.stdout,
        )

        with open(os.path.join(solo, "g.txt"), "w") as fh:
            fh.write("two\n")
        sh([ZF, "changeset", "create", "two", "--author", "t"], solo)
        with open(os.path.join(solo, "h.txt"), "w") as fh:
            fh.write("three\n")
        sh([ZF, "changeset", "create", "three", "--author", "t"], solo)
        r = sh([ZF, "changeset", "commit"], solo)
        out = r.stdout + r.stderr
        record("commit with no id refuses when there are several", r.returncode != 0, out)
        record(
            "the refusal lists the ids so the next call can name one",
            out.count("cs") >= 2,
            out,
        )

        # Nothing pending: a fresh repository with a changed file but no snapshot. The previous
        # two changesets are still pending in `solo`, so this needs its own repository - committed
        # state and pending state are different questions.
        clear = os.path.join(base, "clear")
        os.makedirs(clear)
        sh([ZF, "init"], clear)
        commit(clear, "one\n", "one")
        with open(os.path.join(clear, "i.txt"), "w") as fh:
            fh.write("four\n")
        r = sh([ZF, "changeset", "commit"], clear)
        out = r.stdout + r.stderr
        record(
            "commit with nothing pending says how to make one",
            "gesta changeset create" in out,
            out,
        )

        # checkout defaults to the whole tree, restore refuses without an argument. The
        # asymmetry is deliberate: writing the branch out cannot lose work, discarding cannot be
        # undone. Both are checked, because a default that quietly flips is the failure mode.
        # `commit()` writes f.txt, so that is the tracked path that gets modified and put back;
        # a file this test invents is untracked, and neither command owes it anything.
        tree = os.path.join(base, "tree")
        os.makedirs(tree)
        sh([ZF, "init"], tree)
        commit(tree, "tracked\n", "one")
        with open(os.path.join(tree, "f.txt"), "w") as fh:
            fh.write("MODIFIED\n")
        with open(os.path.join(tree, "untracked.txt"), "w") as fh:
            fh.write("keepme\n")

        r = sh([ZF, "checkout"], tree)
        record(
            "checkout with no argument writes the whole tree out",
            r.returncode == 0 and "restored" in (r.stdout + r.stderr),
            r.stdout + r.stderr,
        )
        with open(os.path.join(tree, "f.txt")) as fh:
            body = fh.read()
        record("checkout put the tracked file back", body == "tracked\n", body)

        with open(os.path.join(tree, "f.txt"), "w") as fh:
            fh.write("MOD2\n")
        r = sh([ZF, "restore"], tree)
        out = r.stdout + r.stderr
        record("restore with no argument refuses", r.returncode != 0, out)
        with open(os.path.join(tree, "f.txt")) as fh:
            still = fh.read()
        record("the refusal left the edit in place", still == "MOD2\n", still)
        record(
            "the refusal names the form that works",
            "gesta restore ." in out,
            out,
        )

        # An untracked file is not the tool's to delete, on either path.
        r = sh([ZF, "restore", "."], tree)
        kept = os.path.exists(os.path.join(tree, "untracked.txt"))
        record(
            "neither command deletes a file the user made",
            r.returncode == 0 and kept,
            f"rc={r.returncode} kept={kept} {r.stdout}{r.stderr}",
        )

        # Every command that needs a name or a path refused with the argument parser's message,
        # which says a token is absent and nothing about the shape. The shape is the part a reader
        # cannot derive: `worktree add` wants a path *and* a branch, in that order.
        for args, must_say in [
            (["worktree", "add"], "worktree add ../other feature"),
            (["worktree", "add", "../x"], "worktree add ../x <branch>"),
            (["worktree", "remove"], "worktree list"),
            (["branch", "create"], "branch create feature"),
            (["branch", "switch"], "branch list"),
            (["branch", "info"], "branch list"),
            (["branch", "merge"], "--target main"),
        ]:
            r = sh([ZF] + args, full)
            out = r.stdout + r.stderr
            record(
                "a missing argument names the shape: " + " ".join(args),
                must_say in out and r.returncode != 0,
                out,
            )

        # Every command in the help output, top level and one level of subcommand, not a hand-picked
        # list. Three earlier passes fixed the commands that came to mind and each reported no work
        # left, and the count still refusing with a bare parser message was eleven after two of
        # them and twenty-seven after the third, because the sweep only looked at top-level names.
        # Reading the surface out of `--help` is what makes the claim about the surface.
        #
        # What counts as fixed is a line the parser would not have written: clap already prints
        # `Usage: gesta changeset create <MESSAGE>`, so the check cannot be "the word required is
        # absent". It looks for a `gesta ...` line after the usage block, which is the example this
        # program adds.
        # Subcommands that loop until killed, kept separate from `skip` because `skip` also skips the
        # parent's own case and `remote` must stay in the sweep for its other subcommands.
        NON_TERMINATING = {("remote", "replicate")}

        def commands_of(prefix):
            listing = sh([ZF, "--help"] if prefix is None else [ZF, prefix, "--help"], full)
            out, seen, found = (listing.stdout or ""), False, []
            for line in out.splitlines():
                if line.strip() == "Commands:":
                    seen = True
                    continue
                if seen:
                    if not line.startswith("  "):
                        break
                    parts = line.split()
                    if parts and parts[0] != "help":
                        found.append(parts[0])
            return found

        # Commands that do not exit on their own, so a timeout says nothing about their messages.
        # Each is covered by its own gate step.
        #
        # `remote replicate` joins this list for a different reason than the other three: it is not a
        # server, it is a loop that follows a branch. Run with no arguments it starts that loop, waits
        # thirty seconds, and hits this sweep's twenty-second timeout - which is the command behaving
        # as documented, not a bare parser message. `bench/replicate.py` drives it with `--once`.
        skip = {"serve", "mcp", "watch"}
        cases = [(c,) for c in commands_of(None) if c not in skip]
        for parent in commands_of(None):
            if parent in skip or parent == "init":
                continue
            for sub in commands_of(parent):
                if (parent, sub) in NON_TERMINATING:
                    continue
                cases.append((parent, sub))

        bare = []
        for case in cases:
            r = sh([ZF, *case], full, timeout=20)
            combined = (r.stdout or "") + (r.stderr or "")
            if "required arguments were not provided" not in combined:
                continue
            hints = [
                l.strip()
                for l in combined.splitlines()
                if l.strip().startswith("gesta ") and not l.strip().startswith("gesta: ")
            ]
            if not hints:
                bare.append(" ".join(case))
        record(
            f"every command that needs an argument also shows one ({len(cases)} commands)",
            not bare,
            ("these show none: " + ", ".join(bare)) if bare else "none",
        )

        passed = sum(1 for _, ok in checks if ok)
        print(f"\n{passed}/{len(checks)} refusal checks pass")
        if passed != len(checks):
            print("\nfailing:")
            for n, ok in checks:
                if not ok:
                    print(f"  - {n}")
        return 0 if passed == len(checks) else 1
    finally:
        shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
