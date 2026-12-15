# Thresholds, in one place

Every number this project states as a performance threshold lives in `bench/thresholds.py`, with the
measurement that produced it, the fixture, the machine and the date. `python3 bench/thresholds.py`
prints the table; `python3 bench/thresholds.py --check` re-measures the cheap ones and fails when one
has drifted past its budget. The gate runs `--check` as the `thresholds` step.

The table refuses to load a row that states a budget with no measurement behind it, and refuses two
rows sharing an id. Both rules exist because a budget without a number is a guess the next reader
treats as a finding.

## Why one file

The numbers here used to live in pages that stated them once and were never re-checked. Each one was
true when written and none was re-checked, so a reader could not tell a measured ceiling from an
intention. Putting them together makes the difference visible in one column: `measured`, and beside it
whether the gate re-measures the row or only records the date it was taken.

## The distinction that matters

`checkable: True` means the gate re-measures it every run, on a throwaway repository, so a regression
shows up as a red step. `checkable: False` means the number is real, dated, and attached to a machine
the gate does not have: a 100,000 file tree, a 94 MB store, or a Linux box with a FUSE mount. Writing
which one a row is stops "we measured this once" from reading as "this is checked".

## The rows that are not passing, and the one that only looks like it

Read `python3 bench/thresholds.py` for the whole table; these are the rows a reader should not miss.

- `agent.tool_ab` measures **1,140 ms** against a **1,200 ms** budget, `within`. It is the tokens an
  agent spends per solved task through gesta against git: 1.14x on the raw count over 6 attempts each,
  and **0.68x** on the rows that never hit an empty reply. That distinction is the point of the row now:
  12 runs produced 7 empty replies for gesta and 5 for git, and a retried turn is the provider's
  accounting, not the tool's friction. The 3.41x this row carried was read off such a run.
- `status.100k` reads **121.1 ms** against a **150 ms** budget, `within`: 21 interleaved rounds on 15/12
  against `6d163e1` on box instabox-grover-hermes gave a median of 121.1 ms (p10 114.4, p90 133.7)
  against `git status` at 81.6 ms on the same tree, **1.48x**, on 100,000 two-line files of 30 bytes each
  in 500 directories of 200 (`bench/scale.py --sizes 100000` built it, `bench/status_vs_git.py --rounds
  21` timed the pair). On the busier box hermes-work the same fixture read 237.2 ms against git 116.2 ms,
  2.04x, on 14/12, so the row was over that budget there; absolute milliseconds move with the machine,
  not the code. The shape that travels is the walk: a frontier of 16+ pending directories now goes to
  four threads, and `GESTA_PROFILE=1` on the 100,000-file tree read `walk 52 -> 21 ms` and `scan 103 ->
  79 ms`, with stat at 33-39 ms and the packed cache answering the scan (`cache pack: packed=true store=0
  ms`, `hash_file calls 0`). Schema 13 answers a scan from one packed blob instead of a map of 100,000
  rows; the pair timed in one session on base 0.16.2 (`a8469e1`) against `25e631c` read **302.4 ms**
  (p10 229.0, p90 317.4) against **201.8 ms** (p10 174.0, p90 230.6), **1.50x**, over 21 interleaved
  rounds on one tree copied twice. This row carried 131 ms and `within` once, and that figure was the
  mistake: it measured `committed_tree_sorted` in isolation rather than the command, which is how this
  page came to contradict `docs/limits.md`. The 200.5 ms on 12/12 and 209.5 ms on 10/12 were this fixture and this procedure. The
  repair history still
  stands: `SELECT path, hash FROM branch_tree ... ORDER BY path` cost 148 ms in `sqlite3` with no gesta
  code in the path, because the view ranks every candidate with
  `ROW_NUMBER() OVER (PARTITION BY branch, path ORDER BY depth)` and sorts into a temp B-tree. Reading
  the one tree a branch names only helped a tree nothing had committed on top of yet: eight commits on a
  500-file repository is eight links, and the branch tree of any repository with history has a parent.
  The current shape merges one list per link in a single pass, newest tree winning and a tombstone
  dropping the path, and measured **148.4 ms through the view against 131.1 ms through the merge** on a
  four-link 100,000-file tree. After the packed cache what is left is the walk and the stat of 100,000
  files, 44 ms and 37 ms of a 117 ms scan, which is the kernel's cost rather than this code's.
- `git.import.100k` is **55.4 s** against a **120 s** budget, `within`. It carried no number for two
  days: the import did not finish in thirty minutes while writing 100,102 objects. Three fixes later it
  does, at 0.55 ms per file against 0.36 at 20,000, which is the number to watch.
- `git.export.100k` is **3.8 s** against a **20 s** budget, `within`. Three runs on 08/12 read 3,697 /
  3,796 / 3,796 ms with packfiles, per-worker read-only connections and `OFS_DELTA` entries. `git add`
  plus `git commit` reads 3,562 to 3,684 ms on the same tree, so the export is **1.03x to 1.07x** -
  level in practice, still not faster, and said that way rather than rounded. Deltas do not move this
  row because every file on it holds unique content; they move the history case, where 40 revisions of
  one 214,752-byte file pack to **25,779 bytes** against git's 14,724 (was 447,087 without deltas).
  `git fsck` is silent, `git index-pack --verify` passes on every pack, and `git ls-tree -r` counts
  exactly 100,000 paths.

A thresholds file that only lists the numbers that pass is a marketing page. A thresholds file that
keeps saying a row fails after it started passing is the same lie in the other direction, which is why
the three bullets above are checked by `bench/thresholds_doc.py`: the document and the table must agree
about which rows are `OVER`, and about which rows have no measurement at all.
