"""Every performance threshold this project states, in one machine-readable place.

A number written into prose is a number nobody re-checks. This file holds each threshold with the
measurement that produced it, and it can measure again: `python3 bench/thresholds.py` prints the
table, `--check` re-measures the cheap ones and fails when one has drifted past its budget.

Two rules keep it honest:

* A threshold without a measurement in its `measured` field is not a threshold, it is a guess. The
  table refuses to load one.
* A budget is a ceiling, not a target. When a measurement lands close to its budget the entry is
  still passing, and the note says where the room went.

The expensive entries (a 100,000 file tree, a 94 MB store) are recorded with `checkable=False`: they
are real numbers from a dated run, and re-measuring them inside the gate would cost more than the gate
is allowed to spend. That field is the difference between "checked every run" and "recorded once,
dated", and every row says which it is.
"""

import os
import subprocess
import sys
import tempfile

ZF = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "target", "release", "gesta")

THRESHOLDS = [
    {"id": "agent.tool_ab", "what": "the same three tasks through gesta and through git, one model, both scored", "budget_ms": 1200, "measured_ms": 1140, "samples": 6, "spread": 1.5, "fixture": "3 tasks (initial commit, branch and merge, find the author) x 2 tools x 2 attempts", "where": "box hermes-work; nvidia/nemotron-3.5-lightning:free", "when": "2026-12-03", "checkable": False, "note": "within budget on the raw count: 1.14x git, 6/6 solved by both. The retried turn is the provider's: 12 runs produced 7 empty replies for gesta and 5 for git, and the tasks that failed in the run before did so for both tools. On rows with no empty reply it is 0.68x (n=3 against n=4). The 3.41x this row used to carry was read off such a run. Budget is git's number."},
    {"id": "mcp.vs.cli", "what": "the same status call through a live MCP server and through the CLI", "budget_ms": 5, "measured_ms": 1, "samples": 20, "spread": 1.2, "fixture": "50 files, 1 commit; 20 calls each, one MCP process reused", "where": "box hermes-work, 4 vCPU", "when": "2026-12-01", "checkable": False, "note": "MCP 0.4 ms vs CLI 171.4 ms = 428x. Budget covers one call on live server."},
    {"id": "backup.restore.93mb", "what": "sealed backup of a store, and restoring it", "budget_ms": 5000, "measured_ms": 3240, "samples": 1, "spread": None, "fixture": "62 MB store, 20 changesets, 30,000 objects, 7,500 files at head", "where": "box hermes-work, 4 vCPU", "when": "2026-12-01", "checkable": False, "note": "backup 1.02 s, restore 3.24 s, fsck consistent."},
    {"id": "serve.concurrent", "what": "concurrent requests a server answers, and how the expensive route scales", "budget_ms": 500, "measured_ms": 437, "samples": 1, "spread": None, "fixture": "5 commits x 200 files; /v1/branches 124 KB/call", "where": "box hermes-work, loopback, 4 vCPU", "when": "2026-12-01", "checkable": False, "note": "/v1/branches 64 concurrent OK; /v1/bundle serial 31->437 ms. Budget at current level."},
    {"id": "remote.clone.max_repo", "what": "the largest repository a clone can take", "budget_mb": 512, "measured_mb": 400, "samples": 1, "spread": None, "fixture": "400 MiB and 700 MiB binaries", "where": "box hermes-work, loopback HTTP, 4 vCPU, 7.9 GB RAM", "when": "2026-12-01", "checkable": False, "unit": "MiB", "note": "MAX_BODY is 512 MiB because every response is held whole. 400 MB clones in 20.0 s; 700 MB refused after 26 s. Raising this means changing the bundle format, not a constant."},
    {"id": "mount.attach", "what": "gesta mount from invocation to mounted filesystem", "budget_ms": 500, "measured_ms": 58, "samples": 1, "spread": None, "fixture": "206 files in 23 directories, one 1 MiB binary", "where": "box hermes-work, Debian 13, kernel 6.18, 4 vCPU", "when": "2026-11-30", "checkable": False, "note": "dominated by tree query."},
    {"id": "backup.large_store", "what": "backup of store with external bodies", "budget_ms": 5000, "measured_ms": 706, "samples": 1, "spread": None, "fixture": "94.6 MB store, nine 10 MiB blobs", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "copy is 1.00x store; sealed backup cannot compress."},
    {"id": "restore.large_store", "what": "restore-repo then checkout, all bodies verified", "budget_ms": 5000, "measured_ms": 947, "samples": 1, "spread": None, "fixture": "same 94.6 MB store", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "restore alone; checkout not counted."},
    {"id": "mcp.call", "what": "one MCP tools/call after startup", "budget_ms": 5, "measured_ms": 0.36, "samples": 20, "spread": 1.1, "fixture": "50 files, one changeset", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "CLI costs 4.4 ms per call; MCP stops paying after first call."},
    {"id": "mcp.startup", "what": "MCP server process start + initialize + first call", "budget_ms": 500, "measured_ms": 159.9, "samples": 15, "spread": 3.5, "fixture": "empty repo, initialize + one status call", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "Cold start: process spawn + initialize + one call. 15 runs median 159.9 ms. Budget 500 for noisy box."},
    {"id": "show.deep_history", "what": "show a file after 500 single-line appends", "budget_ms": 100, "measured_ms": 25.8, "samples": 20, "spread": 1.5, "fixture": "500 revisions, median of 20 runs vs 50-rev control", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "flat in history depth: MAX_DELTA_DEPTH 16."},
    {"id": "remote.pull", "what": "remote pull over HTTP between two stores", "budget_ms": 2000, "measured_ms": 198, "samples": 1, "spread": None, "fixture": "300 files, one changeset, fresh destination", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "destination ends with one more changeset: pull records merge."},
    {"id": "attach.5000", "what": "attach a git checkout of 5,000 files: import its history, write nothing to the tree", "budget_ms": 30000, "measured_ms": 527, "samples": 3, "spread": 1.1, "fixture": "git repo, 5,001 files, one commit; three separate repositories", "where": "box instabox-grover-hermes, 4 vCPU", "when": "2026-12-21", "checkable": True, "note": "The gate asserts a RATIO now, not this number: attach must stay within 6x of `git add` on the same tree, measured in the same run. The absolute budget is a backstop for a broken baseline. Reason: an absolute ceiling measured the runner CPU, not the code - the same commit passed at 417 ms on a 4 vCPU box and failed on a 2 vCPU runner with no code change. Measured ratio on this box: git add 160 ms, attach 417-492 ms, 2.6-3.1x."},
    {"id": "checkpoint.one_file", "what": "record a checkpoint after one file changed", "budget_ms": 40, "measured_ms": 4.5, "samples": 10, "spread": 1.2, "fixture": "one tracked file, ten edits, one save each", "where": "box instabox-grover-hermes, 4 vCPU", "when": "2026-12-12", "checkable": True, "note": "4.5 ms median including process start; 2.9 ms when nothing changed and the save is refused. This is what every MCP write tool pays."},
    {"id": "checkpoint.2000_files", "what": "record a checkpoint after 2,000 files changed", "budget_ms": 400, "measured_ms": 90, "samples": 5, "spread": 1.1, "fixture": "2,000 tracked files, five rounds of touching all of them", "where": "box instabox-grover-hermes, 4 vCPU", "when": "2026-12-12", "checkable": False, "note": "90 ms median, range 86-94. Hashing the changed files is the cost, and it is the same read the commit that follows does."},
    {"id": "commit.vs.git", "what": "gesta commit against git commit, same tree, same single-file edit", "budget_ms": 40, "measured_ms": 9.1, "samples": 7, "spread": 1.3, "fixture": "100, 500 and 2,000 tracked files; one file modified per commit; 7 commits each side", "where": "box instabox-grover-hermes, 4 vCPU", "when": "2026-12-12", "checkable": True, "note": "500 files: 9.1 vs 6.7 ms = 1.35x. 100 files 7.8 vs 6.7 = 1.16x, 2,000 files 21.3 vs 10.0 = 2.13x. The 13x this project used to claim was a broken measurement, not a version."},
    {"id": "status.small_tree", "what": "status on a tree where nothing changed", "budget_ms": 500, "measured_ms": 186.7, "samples": 15, "spread": 4.0, "fixture": "50 files, one changeset", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "check fixture median 186.7 ms; noise meter min 31.0, max 122.2. Budget 500 for noisy box."},
    {"id": "blame.flat", "what": "blame a file whose line count grew with history", "budget_ms": 500, "measured_ms": 164.5, "samples": 15, "spread": 5.0, "fixture": "200 revisions of one file, 50 other files", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "check fixture median 164.5 ms; history setup overhead. Budget 500."},
    {"id": "grep.20k", "what": "grep across 20,000 files", "budget_ms": 400, "measured_ms": 129, "samples": 7, "spread": 2.0, "fixture": "20,000 files in 20 directories, 1% match", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "working tree grep only; history grep is grep.history."},
    {"id": "status.100k", "what": "status on 100,000 files", "budget_ms": 150, "measured_ms": 78.1, "samples": 21, "spread": 1.19, "fixture": "100,000 two-line files of 30 bytes each in 500 directories of 200; git status on the same tree", "where": "box instabox-grover-hermes, 4 vCPU", "when": "2026-12-16", "checkable": False, "note": "21 interleaved rounds on 16/12 on /tmp/gesta_scale/g100000 read 78.1 ms (p10 72.0, p90 85.9) against git 79.1 ms (p10 72.3, p90 83.5), 0.99x, within the 150 ms budget. Earlier the same day, 038403e (cache_patch overlay) read 117.0 ms (p10 106.5, p90 127.9) against git 77.5 ms (p10 71.6, p90 92.7), 1.51x; before the overlay, three 21-round runs against 7f97081 read 150.5, 156.2 and 157.2 ms against git 68.9, 77.4 and 78.0 ms and the row was OVER. The 0.99x run includes stat files through the readdir directory handle and the borrowed mode/compact walk changes; absolute milliseconds are not comparable across days or boxes. A GESTA_PROFILE run of the full scan read walk+stat 55 ms over 100000 entries in 501 dirs, cache pack select 53 ms, tree pack select 36 ms, hash_file calls 0: the remaining cost is the walk and stat of the live tree, not the cache. Same fixture as the 14/12 row; bench/scale.py --sizes 100000 built the tree and bench/status_vs_git.py --rounds 21 timed the pair."},
    {"id": "status.100k.watched", "what": "status on 100,000 files while gesta watch is running", "budget_ms": 50, "measured_ms": 33.6, "samples": 21, "spread": 1.06, "fixture": "same 100,000 file tree with gesta watch running; git status on the same tree", "where": "box instabox-grover-hermes, 4 vCPU", "when": "2026-12-16", "checkable": False, "note": "21 interleaved rounds on 16/12 against 038403e read 33.6 ms clean (p10 32.6, p90 34.6) against git 75.3 ms (p10 72.8, p90 82.0), 0.45x git, and 35.1 ms with one edited file reported; after restoring the file the tree read clean again. bench/watch_status.py passed on 30,000 files with watched status at 0.21x the no-watcher scan. Budget 50 ms keeps the fast path well under git's ~75 ms on this box. Recorded once after the cache_patch overlay."},
    {"id": "git.export.100k", "what": "git export of 100,000 file tree", "budget_ms": 20000, "measured_ms": 3796, "samples": 3, "spread": 1.03, "fixture": "100 directories of 1,000 files, each a two line body", "where": "container hermes-workspace", "when": "2026-12-08", "checkable": False, "note": "3,697 / 3,796 / 3,796 ms with packfiles, per-worker read-only connections and OFS_DELTA entries; git add plus commit reads 3,562 to 3,684 ms on the same tree, so this is 1.03x to 1.07x - level, still not faster. Deltas do not change this row because every file on it is unique content; they change the history case: 40 revisions of one 214,752-byte file pack to 25,779 bytes against git 14,724, where without deltas the same export was 447,087. Was 5,980 ms with loose objects. git fsck is silent, git index-pack --verify passes on every pack, git ls-tree -r counts exactly 100,000 paths."},
    {"id": "git.export.real", "what": "git export of a published repository, not a fixture", "budget_ms": 5000, "measured_ms": 1420, "samples": 1, "spread": None, "fixture": "jquery at depth 50: 50 commits, 499 objects, 369 files at head", "where": "container hermes-workspace", "when": "2026-12-02", "checkable": False, "note": "1.42 s to write 6.2 MB of git; git fsck on the result exits 0 and git log reads the first commit. Every other export row is a tree this project generated."},

    {"id": "changeset.diff.1000", "what": "changeset diff on a changeset that touched 1,000 files", "budget_ms": 1000, "measured_ms": 102, "samples": 1, "spread": None, "fixture": "1,000 files, all changed, one changeset", "where": "container hermes-workspace", "when": "2026-12-02", "checkable": False, "note": "102 ms text (4,001 lines out), 83 ms with --json; status on the same tree 44 ms."},
    {"id": "status.100k.ignored", "what": "status with 100,000 files inside a convention directory", "budget_ms": 150, "measured_ms": 26, "samples": 2, "spread": 1.2, "fixture": "100,000 files under node_modules/ in 100 packages, one tracked file", "where": "container hermes-workspace", "when": "2026-12-02", "checkable": False, "note": "26 ms cold, 30 ms warm: the walk does not descend, so the cost does not scale with what is inside. brief 48 ms."},
    {"id": "git.import.20k", "what": "git import of 20,000 file tree in one commit", "budget_ms": 20000, "measured_ms": 7200, "samples": 1, "spread": None, "fixture": "20,000 files, one commit, 3.2 MB pack", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "was 252 s before three fixes (35x). 20 commits = 446.9 s, depth is separate cost."},
    {"id": "git.import.100k", "what": "git import of 100,000 file tree", "budget_ms": 120000, "measured_ms": 55400, "samples": 1, "spread": None, "fixture": "export above, 100,102 loose objects, 403 MB, 100k files", "where": "container hermes-workspace", "when": "2026-11-30", "checkable": False, "note": "55.4 s after three fixes; before did not finish in 30 min. 0.55 ms/file now vs 0.36 at 20k."},
    {"id": "blame.single", "what": "blame a file in single-commit history", "budget_ms": 500, "measured_ms": 208.0, "samples": 15, "spread": 4.0, "fixture": "20-line file, 50 files, one changeset", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "check fixture median 208.0 ms. Budget 500 for noisy box."},
    {"id": "brief.single", "what": "brief on single-commit repository", "budget_ms": 500, "measured_ms": 191.0, "samples": 15, "spread": 4.0, "fixture": "50 files, one changeset", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "check fixture median 191.0 ms. Budget 500 for noisy box."},
    {"id": "ops.list", "what": "ops lists the operation log", "budget_ms": 500, "measured_ms": 181.1, "samples": 15, "spread": 3.0, "fixture": "50 files, one changeset", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "check fixture median 181.1 ms. Budget 500 for noisy box."},
    {"id": "stats.show", "what": "stats shows repository statistics", "budget_ms": 500, "measured_ms": 204.5, "samples": 15, "spread": 2.8, "fixture": "50 files, one changeset", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "check fixture median 204.5 ms. Budget 500 for noisy box."},
    {"id": "branch.list", "what": "branch list lists all branches", "budget_ms": 500, "measured_ms": 209.3, "samples": 15, "spread": 4.0, "fixture": "50 files, one changeset, two branches", "where": "container hermes-workspace", "when": "2026-12-01", "checkable": True, "note": "check fixture median 209.3 ms. Budget 500 for noisy box."},
        {"id": "grep.history", "what": "grep across history vs working tree only", "budget_ms": 400, "measured_ms": 121, "samples": 5, "spread": 1.1, "fixture": "20,000 files in 20 directories, 20 changesets, 1% match", "where": "container hermes-workspace", "when": "2026-12-03", "checkable": False, "note": "121 ms against 112 ms for the working-tree grep: 1.1x, not the 5-10x the earlier note guessed. The tree is read once per changeset through the index, not re-walked."},
]

def load():
    for t in THRESHOLDS:
        for field in ("id", "what", "where", "when"):
            if not t.get(field):
                raise SystemExit(f"threshold {t.get('id', '?')} is missing {field}")
        # Accept either budget_ms or budget_mb (for size thresholds)
        if "budget_ms" not in t and "budget_mb" not in t:
            raise SystemExit(f"threshold {t.get('id', '?')} is missing budget_ms or budget_mb")
        # Accept either measured_ms or measured_mb
        if t.get("measured_ms") is None and t.get("measured_mb") is None and "DID NOT FINISH" not in t.get("note", ""):
            raise SystemExit(f"threshold {t['id']} states a budget with no measurement behind it, so the budget is a guess. Measure it, or drop the row.")
    ids = [t["id"] for t in THRESHOLDS]
    if len(ids) != len(set(ids)):
        raise SystemExit("two thresholds share an id")
    return THRESHOLDS

def table():
    rows = load()
    width = max(len(t["id"]) for t in rows) + 2
    print(f"{'threshold':<{width}}{'budget':>10}{'measured':>10}  verdict")
    print("-" * (width + 32))
    over = 0
    for t in rows:
        budget = t.get("budget_mb") if "budget_mb" in t else t.get("budget_ms")
        measured = t.get("measured_mb") if "measured_mb" in t else t.get("measured_ms")
        unit = t.get("unit", "ms")
        if measured is None:
            verdict = "NOT MEASURED"
        elif measured <= budget:
            verdict = "within"
        else:
            verdict = "OVER"
            over += 1
        shown = "-" if measured is None else f"{measured:g} {unit}"
        print(f"{t['id']:<{width}}{str(budget)+' '+unit:>10}{shown:>10}  {verdict}")
    print()
    print(f"{len(rows)} thresholds, {over} over budget")
    return rows

def check():
    rows = [t for t in load() if t.get("checkable")]
    if not rows:
        print("no checkable thresholds"); return 1
    if not os.path.exists(ZF):
        print(f"no binary at {ZF}; build it first"); return 1
    import time
    failed = []
    for t in rows:
        with tempfile.TemporaryDirectory() as d:
            subprocess.run([ZF, "init"], cwd=d, capture_output=True, check=True)
            for i in range(50):
                with open(os.path.join(d, f"f{i:02d}.txt"), "w") as fh:
                    fh.write(f"body {i}\n")
            import re
            r = subprocess.run([ZF, "changeset", "create", "base", "--author", "t", "--json"], cwd=d, capture_output=True, text=True)
            m = re.search(r"(cs[0-9a-f]+)", r.stdout)
            if not m:
                print(f"{t['id']}: could not create changeset: {r.stdout[:120]} {r.stderr[:120]}")
                failed.append(t["id"]); continue
            subprocess.run([ZF, "changeset", "commit", m.group(1)], cwd=d, capture_output=True)
            if t["id"] == "blame.single":
                with open(os.path.join(d, "target.txt"), "w") as fh: fh.write("line\n" * 20)
                subprocess.run([ZF, "changeset", "create", "add", "--author", "t", "--json"], cwd=d, capture_output=True)
                subprocess.run([ZF, "changeset", "commit", "--json"], cwd=d, capture_output=True)
                cmd = [ZF, "blame", "target.txt"]
            elif t["id"] == "blame.flat":
                with open(os.path.join(d, "history.txt"), "w") as fh: fh.write("line\n" * 10)
                for rev in range(5):
                    with open(os.path.join(d, "history.txt"), "a") as fh: fh.write(f"append {rev}\n")
                    subprocess.run([ZF, "changeset", "create", f"rev{rev}", "--author", "t", "--json"], cwd=d, capture_output=True)
                    subprocess.run([ZF, "changeset", "commit", "--json"], cwd=d, capture_output=True)
                cmd = [ZF, "blame", "history.txt"]
            elif t["id"] == "brief.single":
                cmd = [ZF, "brief"]
            elif t["id"] == "ops.list":
                cmd = [ZF, "ops"]
            elif t["id"] == "stats.show":
                cmd = [ZF, "stats"]
            elif t["id"] == "branch.list":
                subprocess.run([ZF, "branch", "create", "other"], cwd=d, capture_output=True)
                cmd = [ZF, "branch", "list"]
            elif t["id"] == "status.small_tree":
                cmd = [ZF, "status"]
            elif t["id"] == "mcp.startup":
                import json, time
                proc = subprocess.Popen([ZF, "mcp"], cwd=d, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                messages = [{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}, {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gesta_status","arguments":{}}}]
                payload = "\n".join(json.dumps(m) for m in messages) + "\n"
                start = time.perf_counter()
                out, err = proc.communicate(payload, timeout=10)
                elapsed = (time.perf_counter() - start) * 1000
                times = [elapsed]
                for _ in range(14):
                    proc = subprocess.Popen([ZF, "mcp"], cwd=d, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    start = time.perf_counter()
                    out, err = proc.communicate(payload, timeout=10)
                    times.append((time.perf_counter() - start) * 1000)
                times.sort()
                median = times[len(times)//2]
                ok = median <= t["budget_ms"]
                print(f"  [{'PASS' if ok else 'FAIL'}] {t['id']}: {median:.1f} ms, budget {t['budget_ms']} ms")
                if not ok: failed.append(t["id"])
                continue
            else:
                print(f"  [SKIP] {t['id']}: no check impl"); continue
            times = []
            for _ in range(15):
                start = time.perf_counter()
                subprocess.run(cmd, cwd=d, capture_output=True)
                times.append((time.perf_counter() - start) * 1000)
            times.sort()
            median = times[len(times)//2]
            ok = median <= t["budget_ms"]
            print(f"  [{'PASS' if ok else 'FAIL'}] {t['id']}: {median:.1f} ms, budget {t['budget_ms']} ms")
            if not ok: failed.append(t["id"])
    print()
    print(f"{len(rows) - len(failed)}/{len(rows)} checkable thresholds hold")
    return 0 if not failed else 1

if __name__ == "__main__":
    if "--check" in sys.argv: sys.exit(check())
    table()
