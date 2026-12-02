# Speed, measured

Every number here is wall clock on this machine, measured by `bench/throughput.py` against git on the
same tree at the same moment. Nothing is estimated. Re-run that file on your own machine before
believing a figure, because the absolute numbers depend on disk and on whether the tree is in the page
cache.

## The short version

A commit costs about **4x** what git costs. A status costs about **1.5x** at 500 files and **2.4x** at
2000. `blame` and `log` are level with git, and `blame` is often faster.

The commit gap is a design cost, not a defect, and it is worth knowing what buys it:

| What happens on a commit | Why it is there |
|---|---|
| Read the previous version's object | to compute a delta and to attribute lines |
| Line diff against the previous version | so `blame` answers without walking history later |
| Write blame ranges for the changed lines | the same work, done at commit time rather than at read time |
| Store a delta, not a full body | to keep a long editing history small |

Git defers all of that: `blame` walks history when asked, and packs are built later by `gc`. So git
pays at read time and at collection time, and this tool pays at write time. Neither number alone says
which is better; a session that writes a thousand times and never reads blame is a session where this
tool's choice is the wrong one.

## The numbers

500 files, one file edited per operation:

```
status, 500 files clean            gesta  3.4 ms | git  2.1 ms |  1.58x slower
status, 1 file edited              gesta  3.6 ms | git  2.7 ms |  1.32x slower
diff, 1 file                       gesta  3.3 ms | git  2.1 ms |  1.54x slower
commit, 1 file                     gesta 19.9 ms | git  4.8 ms |  4.18x slower
log, last 10                       gesta  1.8 ms | git  1.7 ms |  1.05x slower
blame, small file                  gesta  2.1 ms | git  2.2 ms |  0.94x faster
```

2000 files:

```
status, 2000 files clean           gesta  8.3 ms | git  3.5 ms |  2.36x slower
status, 1 file edited              gesta  8.0 ms | git  3.2 ms |  2.48x slower
diff, 1 file                       gesta  8.2 ms | git  3.1 ms |  2.62x slower
commit, 1 file                     gesta 23.2 ms | git  7.8 ms |  2.99x slower
log, last 10                       gesta  2.1 ms | git  1.9 ms |  1.11x slower
blame, small file                  gesta  2.1 ms | git  3.1 ms |  0.67x faster
```

## What the commit cost depends on

Measured separately, so the shape is visible:

| Tree | Commit |
|---|---|
| 1 file | 30 ms |
| 100 files | 28 ms |
| 500 files | 28 ms |

The cost does not follow the size of the repository. That is the property worth having: a commit in a
repository of 10000 files costs what a commit in a repository of one file costs, which is the reason
the branch tree is stored rather than rebuilt.

It does follow the size of the file being committed, because blame is a line diff:

| Lines in the changed file | Commit |
|---|---|
| 10 | 30 ms |
| 500 | 28 ms |
| 2000 | 43 ms |

A commit that touches one line of a 2000 line file pays for a diff of 2000 lines. That is the one
place this design is quadratic where git is not, and it is worth knowing before committing a generated
file.

A third cost sits on the commit path that is easy to attribute to the wrong thing:
`refuse_secrets` runs the leak scanner over the body of every file in the changeset. That is regex
work proportional to the file, so it belongs to the property below, not to the history. Measured on
two repositories of the same shape, one at 100 commits and one at 1000, the scanner went from 8 ms to
42 ms, because a bench that appends one line per commit had made the file 7.5x longer. The commit
itself did not move.

Two properties are easy to confuse here, and the benches keep them apart.

**The cost follows the file.** `bench/file_growth.py` holds the history at one commit and varies the
file: 20 to 8000 lines, 400x, costs 1.40x. The diff is linear in the file and that is the design.

**The cost does not follow the history.** `bench/long_history.py` holds the file at twenty lines and
varies the history: 100 to 1000 commits, 10x, costs 0.89x. A commit on a small file costs what it
costs whether the repository holds a hundred changesets or a thousand.

Getting to that number took three separate corrections, and each one had made the bench measure
itself rather than the commit:

1. The bench appended one line per commit, so the history grew and the file grew together and the
   ratio could not be attributed to either. It now holds the file fixed.
2. Setup commits wrote to one growing file and left it in the tree. `changeset create` scans and
   hashes every file in the working tree, so by the first timed commit the scan was walking a file
   the setup had built: 35 ms at 100 commits against 107 ms at 1000, while the commit itself was
   1.3 ms against 1.5 ms. Each setup commit now writes its own file and deletes it.
3. `migrate` ran its whole body on every open: 28 `CREATE ... IF NOT EXISTS` statements plus a
   dozen column probes, then `init_schema`, then `Ok(true)` regardless. A write transaction costs far
   more on a large database with a dirty WAL, so the same fixed work took 6.7 ms at 100 commits and
   31 ms at 1000. It now stamps `PRAGMA user_version` and skips the body when the shape is current.

Four other things rose with the history for reasons unrelated to blame, and they are fixed too: the
delta base comparison walked the whole of both bodies (now a 4096 byte window), the chain depth was
asked before the cheap prefix probe rejected a candidate, the size band covered 495 objects at 1000
commits against 50 at 100 (now a narrow band ordered by `created_at`), and the index that serves
that query orders by `(size, created_at)` rather than size alone.

`recompute_blame` reads the blame ranges of the previous version and expands them to one entry per
line before matching. That is linear in the file, not in the history: a 400 line file and a 4000
line file differ by 4 ms, so it is the property measured above rather than a slope in the history,
and it does not need a bound - it needs the range
match to run over ranges instead of expanded lines, and that is a change to the algorithm rather than
a limit on it.

So the growth is real, is measured on a clean runner (6.2 to 36.8 ms over a tenfold history), and is
not explained by the size of the file or the length of the path's history. What is known is that it
lives in the base search: turning `find_delta_base` off brought the same bench from 5.98x to 1.58x.
The four causes found there are fixed. The remainder is not attributed, and the honest reading of a
red gate here is that the bound is not yet found rather than that the cost is inherent.

## Startup

A command that does no work at all costs about 2 ms: open the database, read the schema version, close.
`log --limit 1` is 3 ms and `status` on an unchanged tree is 3 ms, which is the floor. Nothing in the
figures above is process startup; all of it is work.

## History questions

A question about ancestry - is this an ancestor of that, what is the merge base, which changesets
separate these two points - is answered by walking parents. Wren, Jujutsu, Sapling and Dolt all
answer it from an index instead, and Wren writes the rule down as an invariant: a history query may
not scan the commit log. That is a design this store has not adopted, and `docs/git-parity.md` records
it as an open gap rather than a closed one.

What changed here is the shape of the walk, not the walk. `ancestors` used to ask the database for a
row's parents every time it visited one, and `merge_bases` calls it once per input and again for every
common ancestor, so a merge base on a forked history was a query per step per candidate. The whole
parent table is now read once and used for every walk inside one answer.

The shape is counted rather than timed, because the two timed benches that used to live here
(`merge_base_cost.py`, `history_slope.py`) measured two commands and subtracted one from the other,
and on a shared host that subtraction sometimes came out negative. `status` alternates between 23 ms
and 120 ms within one run of twenty-five samples there, so a walk of under 10 ms cannot be separated
from process startup at any sample count, and the step had to accept "cannot separate" as a pass,
which is a check that cannot fail.

What replaced them is a test that counts SQLite statements. `merge_bases` is asked for the base of a
fork on 8 changesets and on 400, and the count must be the same both times:

| history | statements started |
|---|---|
| 8 changesets | 4 |
| 400 changesets | 4 |

With the per-step read put back it reports 13 and 405, so the count is what moves when the defect
returns. A count has no timing in it: nothing about the host, the load, or the container changes it.

Each committed changeset now carries a `generation` number - one more than its highest parent, the
number git, Jujutsu, Sapling and Wren all keep. It is written at commit time and a migration fills it
for a repository that predates the column. Nothing reads it yet: pruning a walk by generation is the
next step, and recording the number without using it is a schema change, not an optimisation.

## A real repository, not a fixture

Every number above comes from trees the benches build, because a fixture can be re-run. One measurement
on a published repository shows what those trees are hiding: jquery, cloned shallow.

```
git clone --depth 50 https://github.com/jquery/jquery    2.4 s, 4.9 MB, 50 commits
gesta init && gesta git import <that clone>              0.7 s, 499 objects, consistent

gesta fsck     0.03 s
gesta log      0.03 s
gesta status   0.04 s
store          4.0 MB
```

Importing 50 commits of real content costs less than a second, and the store is smaller than the git
clone it came from. The interesting part is what happened to the tags: the shallow clone's history stops
50 commits back, tags point at commits older than that, and the import says so rather than inventing
them.

```
skipped tag: 4.1.0 names e333e80382f2..., which this clone does not have
```

That is the line a migration reads to know a tag did not come across, and it is why the migration guide
asks for `fsck` and `tag --list` rather than trusting the import's exit code. A depth is a promise about
history, and a tag older than the cut is outside it.

What this does **not** say: how the numbers scale to a depth of 50,000. A shallow import is the case
that fits on one machine; `bench/rebuild_cost.py` measures the slope of the expensive part, and
`docs/limits.md` records what is not reclaimed.

## What is not measured here

- Concurrent writers: `bench/many_writers.py` covers the shape, not the absolute cost.
- Network operations: `bench/http_remote.py` and `bench/tls.py` cover correctness, not speed.
- Rebuilding blame for a whole imported history: `bench/rebuild_cost.py` measures the slope and the
  numbers are printed rather than asserted, because the cost depends on how many versions a path has
  and there is no single threshold that would be true for every repository.

## The same binary on a second machine, and what it says about every ratio here

Every number on this page was taken on one host: Docker Desktop, a bind mount from Windows, 4 vCPU. A
single host cannot tell "the code is slow" from "this filesystem is slow", so the same 9.9 MB binary -
checked by `sha256sum` on both sides - ran the same fixture on an instabox Linux host with the same 4
vCPU.

```
step                            Docker Desktop / WSL2   instabox Linux
python startup                                     7.1 ms          9.1 ms
stat 1,000 files                                   2.3 ms          1.4 ms
write 1,000 files                                 17.8 ms         13.1 ms
gesta status, clean                               38.7 ms          7.3 ms
gesta status, one file changed                   106.9 ms         43.2 ms
gesta log, 20 entries                             22.9 ms          1.3 ms
gesta first commit                               189.7 ms        129.0 ms
git status, clean                                  1.6 ms          3.7 ms
git status, one file changed                       4.4 ms          9.2 ms
git log, 20 entries                                0.7 ms          0.7 ms
git first commit                                  12.7 ms         12.9 ms
```

Two readings matter, and they point in opposite directions:

- **The machines are comparable.** Python startup, 1,000 writes and 1,000 stats are within 1.6x, so
  neither host is starved and the fixture is the same work.
- **gesta is 5x faster here and 17x faster at `log` on the second host**, while git is *slower* there
  (1.6 to 3.7 ms on a clean `status`). The ratio between the two tools therefore moves by an order of
  magnitude between hosts, and none of it is about algorithms.

The cause is what each tool does to the filesystem. A store opened across a bind mount from another
operating system pays for every small write and for every page of SQLite it touches; git reads one packed
index and stats the tree. On a native filesystem that penalty disappears and the gap collapses from
16x-28x to about 2x-5x.

So `bench/monorepo.py` reports the ratio for **this** host and says so. `bench/second_machine.py` is the
fixture that makes the comparison possible: it prints JSON, has no opinions, and can be run anywhere the
binary runs.
