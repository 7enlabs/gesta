# Thresholds, in one place

Every number this project states as a performance threshold lives in `bench/thresholds.py`, with the
measurement that produced it, the fixture, the machine and the date. `python3 bench/thresholds.py`
prints the table; `python3 bench/thresholds.py --check` re-measures the cheap ones and fails when one
has drifted past its budget. The gate runs `--check` as the `thresholds` step.

The table refuses to load a row that states a budget with no measurement behind it, and refuses two
rows sharing an id. Both rules exist because a budget without a number is a guess the next reader
treats as a finding.

## Why one file

The numbers here were scattered across `docs/speed.md`, `docs/storage.md` and the roadmap. Each one was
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
- `status.100k` reads **209 ms** against a **150 ms** budget, `OVER` by 40 percent. Three bench runs on
  10/12 read minimums of 193.3, 196.2 and 180.1 ms with a 209.5 ms median, both through
  `bench/status_breakdown.py --files 100000` and through `bench/throughput.py`. The 149 ms this row
  carried was measured on 06/12 and the same fixture on the same container no longer reproduces it; the
  row now says over rather than keeping a number that stopped being true. Where the time is: 30.9 ms
  fixed cost, 143.8 ms building `ls` over the tree (a 100,000-entry map plus 100,000 printed lines),
  30.0 ms database and the rest. The walk cannot be isolated by subtracting a run with no tree, because
  that run pays the largest lookup; `bench/status_breakdown.py` prints that as `walk_note`.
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
