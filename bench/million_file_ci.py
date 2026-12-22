#!/usr/bin/env python3
"""Exercise gesta against a million physical files and leave only a small report."""

import json
import os
import sqlite3
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

BIN = Path(os.environ.get("GESTA_BIN", "target/release/gesta")).resolve()
FILES = int(os.environ.get("GESTA_MILLION_FILES", "1000000"))
FILES_PER_DIR = 1000


def run(root: Path, args: list[str], *, stdout=subprocess.PIPE):
    started = time.perf_counter()
    proc = subprocess.run(
        [str(BIN), *args],
        cwd=root,
        stdout=stdout,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - started) * 1000
    if proc.returncode:
        detail = proc.stderr[-2000:] if proc.stderr else ""
        raise RuntimeError(f"gesta {' '.join(args)} exited {proc.returncode}: {detail}")
    return proc, elapsed_ms


def fixture(root: Path) -> int:
    directories = (FILES + FILES_PER_DIR - 1) // FILES_PER_DIR
    written = 0
    for directory in range(directories):
        path = root / f"d{directory:03d}"
        path.mkdir()
        first = directory * FILES_PER_DIR
        last = min(first + FILES_PER_DIR, FILES)
        for number in range(first, last):
            (path / f"f{number:06d}.py").write_text(
                f"def f{number}():\n    return {number}\n", encoding="utf-8"
            )
            written += 1
    physical = sum(len(files) for _, _, files in os.walk(root))
    if written != FILES or physical != FILES:
        raise RuntimeError(f"fixture count mismatch: wrote={written}, physical={physical}, expected={FILES}")
    return directories


def database_counts(root: Path) -> dict[str, int]:
    with sqlite3.connect(root / ".gesta" / "gesta.db") as conn:
        return {
            "changesets": conn.execute("SELECT COUNT(*) FROM changesets").fetchone()[0],
            "committed_changesets": conn.execute(
                "SELECT COUNT(*) FROM changesets WHERE status='committed'"
            ).fetchone()[0],
            "changeset_files": conn.execute(
                "SELECT COUNT(*) FROM changeset_files"
            ).fetchone()[0],
            "branch_tree": conn.execute("SELECT COUNT(*) FROM branch_tree").fetchone()[0],
        }


def timing(samples: list[float]) -> dict[str, object]:
    return {
        "samples_ms": [round(sample, 2) for sample in samples],
        "median_ms": round(statistics.median(samples), 2),
        "min_ms": round(min(samples), 2),
        "max_ms": round(max(samples), 2),
    }


def main() -> None:
    if FILES < 1:
        raise SystemExit("GESTA_MILLION_FILES must be at least 1")
    if not BIN.is_file():
        raise SystemExit(f"binary not found: {BIN}")
    version = subprocess.check_output([str(BIN), "--version"], text=True).strip()

    with tempfile.TemporaryDirectory(prefix="gesta-million-") as scratch:
        root = Path(scratch) / "repo"
        root.mkdir()
        directories = fixture(root)
        run(root, ["init"])

        # Suppress create's one-line-per-path listing; retrieve pending id from SQLite instead.
        _, create_ms = run(
            root,
            ["changeset", "create", "million-file-ci", "--author", "ci-scale-proof"],
            stdout=subprocess.DEVNULL,
        )
        with sqlite3.connect(root / ".gesta" / "gesta.db") as conn:
            pending = conn.execute(
                "SELECT id FROM changesets WHERE status='pending' ORDER BY rowid DESC LIMIT 1"
            ).fetchone()
        if pending is None:
            raise RuntimeError("changeset create returned success but wrote no pending changeset")
        _, commit_ms = run(
            root,
            ["changeset", "commit", pending[0]],
            stdout=subprocess.DEVNULL,
        )

        counts = database_counts(root)
        if counts["committed_changesets"] != 1:
            raise RuntimeError(f"expected one committed changeset, got {counts}")
        for table in ("changeset_files", "branch_tree"):
            if counts[table] != FILES:
                raise RuntimeError(f"{table} has {counts[table]} rows, expected {FILES}")

        # Count actual user paths independently of the database representation.
        listed = root / "tree.paths"
        with listed.open("w", encoding="utf-8") as output:
            ls_proc, ls_ms = run(root, ["ls"], stdout=output)
        del ls_proc
        with listed.open("r", encoding="utf-8") as paths:
            ls_count = sum(1 for _ in paths)
        listed.unlink()
        if ls_count != FILES:
            raise RuntimeError(f"gesta ls returned {ls_count} paths, expected {FILES}")

        clean, _ = run(root, ["status", "--json"])
        clean_status = json.loads(clean.stdout)
        if any(clean_status[key] for key in ("added", "modified", "deleted")):
            raise RuntimeError(f"clean status reported changes: {clean_status}")
        if clean_status["unchanged"] != FILES:
            raise RuntimeError(f"clean status counted {clean_status['unchanged']} files, expected {FILES}")

        clean_samples = []
        for _ in range(4):  # first read is warm-up, remaining three form the measurement
            _, elapsed = run(root, ["status", "--quiet"], stdout=subprocess.DEVNULL)
            clean_samples.append(elapsed)
        clean_samples = clean_samples[1:]

        sample_path = root / "d000" / "f000000.py"
        sample_path.write_text(
            sample_path.read_text(encoding="utf-8") + "# edited by CI\n", encoding="utf-8"
        )
        dirty, _ = run(root, ["status", "--json"])
        dirty_status = json.loads(dirty.stdout)
        if dirty_status["modified"] != ["d000/f000000.py"]:
            raise RuntimeError(f"dirty status reported wrong path set: {dirty_status}")
        if dirty_status["unchanged"] != FILES - 1:
            raise RuntimeError(f"dirty status unchanged count was wrong: {dirty_status['unchanged']}")

        dirty_samples = []
        for _ in range(4):
            _, elapsed = run(root, ["status", "--quiet"], stdout=subprocess.DEVNULL)
            dirty_samples.append(elapsed)
        dirty_samples = dirty_samples[1:]

        run(root, ["fsck", "--quiet"], stdout=subprocess.DEVNULL)
        report = {
            "binary": version,
            "files": FILES,
            "directories": directories,
            "database": counts,
            "ls_paths": ls_count,
            "create_ms": round(create_ms, 2),
            "commit_ms": round(commit_ms, 2),
            "ls_ms": round(ls_ms, 2),
            "status_clean": timing(clean_samples),
            "status_dirty": timing(dirty_samples),
            "dirty_path": "d000/f000000.py",
            "fsck": "passed",
        }
        print(json.dumps(report, sort_keys=True, indent=2))
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary:
            with open(summary, "a", encoding="utf-8") as output:
                output.write("## Gesta million-file CI proof\n\n")
                output.write(f"- Binary: `{version}`\n- Files: {FILES:,}\n")
                output.write(f"- Directories: {directories:,}\n- `ls` paths: {ls_count:,}\n")
                output.write(f"- `changeset_files` rows: {counts['changeset_files']:,}\n")
                output.write(f"- `branch_tree` rows: {counts['branch_tree']:,}\n")
                output.write(f"- Commit time: {commit_ms / 1000:.2f} s\n")
                output.write(
                    f"- Clean status median: {statistics.median(clean_samples) / 1000:.2f} s\n"
                )
                output.write(
                    f"- Dirty status median: {statistics.median(dirty_samples) / 1000:.2f} s\n"
                )
                output.write("- `fsck`: passed\n")


if __name__ == "__main__":
    main()
