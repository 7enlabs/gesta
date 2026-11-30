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

## Two rows are not passing, and say so

- `status.100k` measures **310 ms** against a **150 ms** budget. It is over, the row says `OVER`, and
  the note records why one change cannot fix it: no single phase is above 40 percent of the time.
- `git.import.100k` has **no measurement**: the import did not finish in 30 minutes while writing
  100,102 objects. The row is `NOT MEASURED`, which is the honest form of "we do not know yet".

A thresholds file that only lists the numbers that pass is a marketing page. These two rows are the
reason this one is not.
