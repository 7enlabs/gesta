#!/usr/bin/env python3
"""Exercise physical million-file clone, push, backup, and restore paths."""

import hashlib
import json
import os
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

BIN = Path(os.environ.get("GESTA_BIN", "target/release/gesta")).resolve()
FILES = int(os.environ.get("GESTA_MILLION_FILES", "1000000"))
FILES_PER_DIR = 1000


def run(root: Path, args: list[str], *, stdout=subprocess.PIPE, extra_env=None):
    started = time.perf_counter()
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    proc = subprocess.run(
        [str(BIN), *args],
        cwd=root,
        stdout=stdout,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
        env=env,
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


def physical_files(root: Path) -> int:
    total = 0
    for directory, subdirs, files in os.walk(root):
        subdirs[:] = [name for name in subdirs if name != ".gesta"]
        total += len(files)
    return total


def clear_worktree(root: Path) -> None:
    for child in root.iterdir():
        if child.name == ".gesta":
            continue
        if child.is_dir() and not child.is_symlink():
            shutil.rmtree(child)
        else:
            child.unlink()


def verify_file_count(root: Path, expected: int, label: str) -> None:
    actual = physical_files(root)
    if actual != expected:
        raise RuntimeError(f"{label} has {actual} physical files, expected {expected}")


def fixture_bytes(number: int) -> bytes:
    return f"def f{number}():\n    return {number}\n".encode()


def verify_fixture(root: Path, label: str, first_bytes: bytes | None = None) -> None:
    verify_file_count(root, FILES, label)
    for number in range(FILES):
        path = root / f"d{number // FILES_PER_DIR:03d}" / f"f{number:06d}.py"
        expected = first_bytes if number == 0 and first_bytes is not None else fixture_bytes(number)
        if path.read_bytes() != expected:
            raise RuntimeError(f"{label} content mismatch at {path.relative_to(root)}")


def branch_heads(root: Path) -> list[tuple[str, str | None]]:
    with sqlite3.connect(root / ".gesta" / "gesta.db") as conn:
        return conn.execute("SELECT name, head FROM branches ORDER BY name").fetchall()


def branch_tree_digest(root: Path) -> str:
    digest = hashlib.sha256()
    with sqlite3.connect(root / ".gesta" / "gesta.db") as conn:
        rows = conn.execute("SELECT branch, path, hash FROM branch_tree ORDER BY branch, path")
        for branch, path, body_hash in rows:
            digest.update(branch.encode())
            digest.update(b"\0")
            digest.update(path.encode())
            digest.update(b"\0")
            digest.update(body_hash.encode())
            digest.update(b"\n")
    return digest.hexdigest()


def clone_push_backup_restore(root: Path, report: dict[str, object]) -> None:
    remote = root.parent / "remote"
    clone = root.parent / "clone"
    backup = root.parent / "snapshot.gesta"
    passphrase = "million-file-ci-backup-passphrase"
    edited = b"edited after clone\n"

    run(root, ["remote", "add", "origin", str(remote)])
    _, report["push_seed_ms"] = run(
        root, ["remote", "push", "origin", "--branch", "main"], stdout=subprocess.DEVNULL
    )
    remote_counts = database_counts(remote)
    if remote_counts["committed_changesets"] != 1 or remote_counts["changeset_files"] != FILES:
        raise RuntimeError(f"initial remote push row counts are wrong: {remote_counts}")

    # Free the seed worktree before materializing clone, while keeping the pushed store.
    clear_worktree(root)
    _, report["clone_ms"] = run(
        root, ["remote", "clone", str(remote), str(clone)], stdout=subprocess.DEVNULL
    )
    verify_fixture(clone, "clone")
    clone_counts = database_counts(clone)
    if clone_counts["committed_changesets"] != 1 or clone_counts["changeset_files"] != FILES:
        raise RuntimeError(f"clone row counts are wrong: {clone_counts}")

    sample = clone / "d000" / "f000000.py"
    sample.write_bytes(edited)
    _, report["clone_edit_create_ms"] = run(
        clone,
        ["changeset", "create", "roundtrip-edit", "--author", "ci-scale-proof"],
        stdout=subprocess.DEVNULL,
    )
    with sqlite3.connect(clone / ".gesta" / "gesta.db") as conn:
        pending = conn.execute(
            "SELECT id FROM changesets WHERE status='pending' ORDER BY rowid DESC LIMIT 1"
        ).fetchone()
    if pending is None:
        raise RuntimeError("clone edit created no pending changeset")
    _, report["clone_edit_commit_ms"] = run(
        clone, ["changeset", "commit", pending[0]], stdout=subprocess.DEVNULL
    )
    _, report["push_update_ms"] = run(
        clone, ["remote", "push", "origin", "--branch", "main"], stdout=subprocess.DEVNULL
    )
    pushed = database_counts(remote)
    pushed_heads = branch_heads(remote)
    pushed_tree = branch_tree_digest(remote)
    if pushed["committed_changesets"] != 2 or pushed["branch_tree"] != FILES:
        raise RuntimeError(f"remote did not receive second changeset: {pushed}")
    _, report["repeat_push_ms"] = run(
        clone, ["remote", "push", "origin", "--branch", "main"], stdout=subprocess.DEVNULL
    )
    repeated_push = database_counts(remote)
    repeated_heads = branch_heads(remote)
    repeated_tree = branch_tree_digest(remote)
    if repeated_push != pushed or repeated_heads != pushed_heads or repeated_tree != pushed_tree:
        raise RuntimeError(
            f"repeated push changed remote state: counts={pushed}->{repeated_push}, heads_equal={pushed_heads == repeated_heads}, tree_equal={pushed_tree == repeated_tree}"
        )

    shutil.rmtree(clone)
    _, report["updated_clone_ms"] = run(
        root, ["remote", "clone", str(remote), str(clone)], stdout=subprocess.DEVNULL
    )
    verify_fixture(clone, "updated clone", edited)
    snapshot_heads = branch_heads(clone)

    child_tmp = root.parent / "tmp"
    child_tmp.mkdir(mode=0o700)
    backup_env = {"GESTA_BACKUP_PASSPHRASE": passphrase, "TMPDIR": str(child_tmp), "TEMP": str(child_tmp), "TMP": str(child_tmp)}
    _, report["backup_ms"] = run(
        clone, ["backup", str(backup)], stdout=subprocess.DEVNULL, extra_env=backup_env
    )
    run(clone, ["verify-backup", str(backup)], stdout=subprocess.DEVNULL, extra_env=backup_env)
    wrong_passphrase = subprocess.run(
        [str(BIN), "verify-backup", str(backup)],
        cwd=clone,
        text=True,
        capture_output=True,
        env={**os.environ, **backup_env, "GESTA_BACKUP_PASSPHRASE": "intentionally-wrong-passphrase"},
    )
    if wrong_passphrase.returncode <= 0 or "wrong passphrase" not in wrong_passphrase.stderr + wrong_passphrase.stdout:
        raise RuntimeError("encrypted backup did not report the expected authentication refusal")
    report["backup_bytes"] = backup.stat().st_size

    shutil.rmtree(root)
    shutil.rmtree(clone)
    shutil.rmtree(remote)
    root.mkdir()
    run(root, ["init"], stdout=subprocess.DEVNULL)
    refusal = subprocess.run(
        [str(BIN), "restore-repo", str(backup)],
        cwd=root,
        text=True,
        capture_output=True,
        env={**os.environ, **backup_env},
    )
    if refusal.returncode == 0 or "Pass --yes" not in refusal.stderr + refusal.stdout:
        raise RuntimeError("restore must refuse without --yes")
    leaked = list(child_tmp.iterdir())
    if leaked:
        raise RuntimeError(f"refused sealed restore left plaintext temp file(s): {leaked}")
    _, report["restore_ms"] = run(
        root, ["restore-repo", str(backup), "--yes"], stdout=subprocess.DEVNULL, extra_env=backup_env
    )
    run(root, ["checkout", "."], stdout=subprocess.DEVNULL)
    verify_fixture(root, "restored repository", edited)
    restored_counts = database_counts(root)
    if restored_counts["committed_changesets"] != 2 or restored_counts["branch_tree"] != FILES:
        raise RuntimeError(f"restored row counts are wrong: {restored_counts}")
    if branch_heads(root) != snapshot_heads:
        raise RuntimeError("restored branch heads or trees differ from the snapshot")
    _, report["repeat_restore_ms"] = run(
        root, ["restore-repo", str(backup), "--yes"], stdout=subprocess.DEVNULL, extra_env=backup_env
    )
    repeat_restored = database_counts(root)
    if repeat_restored != restored_counts or branch_heads(root) != snapshot_heads:
        raise RuntimeError(f"repeated restore changed store: before={restored_counts}, after={repeat_restored}")
    run(root, ["checkout", "."], stdout=subprocess.DEVNULL)
    verify_fixture(root, "repeated restore", edited)
    run(root, ["fsck", "--quiet"], stdout=subprocess.DEVNULL)
    report["restored_database"] = restored_counts
    report["clone_push_backup_restore"] = "passed"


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
        roundtrip = {}
        clone_push_backup_restore(root, roundtrip)
        report = {
            **roundtrip,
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
                output.write(f"- Clone / push / backup / restore: {report['clone_push_backup_restore']}\n")
                output.write(
                    f"- Push seed: {report['push_seed_ms'] / 1000:.2f} s; clone: {report['clone_ms'] / 1000:.2f} s; update push: {report['push_update_ms'] / 1000:.2f} s\n"
                )
                output.write(
                    f"- Backup: {report['backup_ms'] / 1000:.2f} s; restore: {report['restore_ms'] / 1000:.2f} s; backup bytes: {report['backup_bytes']:,}\n"
                )


if __name__ == "__main__":
    main()
