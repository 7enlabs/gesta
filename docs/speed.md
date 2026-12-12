# Speed, measured

Every number here is wall clock on this machine, measured by `bench/throughput.py` against git on the
same tree at the same moment. Nothing is estimated. Re-run that file on your own machine before
believing a figure, because the absolute numbers depend on disk and on whether the tree is in the page
cache.

## The short version

A commit costs about **13x** what git costs at 500 files and **7x** at 2000. A status costs about **3.6x**
at 500 files and **3.3x** at 2000. `blame` is level with git, and `log` is about 1.6x.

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

## Where a commit's 60 ms goes

An earlier version of this section said the commit gap was mostly one pragma: 58.2 ms as shipped
against 18.7 ms with the close-time checkpoint off. **That does not reproduce, and the pair was
measured wrong.** Both binaries shared one repository, so each one started from the state the other
had left: the build that keeps its log hands the next run a 400 KB log to index, and the build that
truncates it hands the next run nothing. The two were timing each other's leftovers.

Measured again with each binary against its own 500-file repository, alternating, twelve rounds:

```
                              median     min
as shipped                     60.0 ms   59.1
no checkpoint on close         81.5 ms   61.9
```

At best the two are equal; the build that keeps its log is slower, because a process that opens a
store with an un-checkpointed log rebuilds the log index before it can read anything. The pragma is
not in the tree and is not on a list of things to try again.

What the number does show is that a two-process commit is two process starts, and the start is not
free here. `gesta --version` takes **0.9 ms** from the container's own filesystem and **14.9 ms** from
the bind mount this repository lives on, because the 10.9 MB binary has to be paged in across the
mount. Two starts is therefore about 30 ms of the 60 before any store work happens. That is the part
a live MCP server removes: it does not exec anything, which is why the same commit costs 0.36 to 0.4 ms
over the protocol instead of 60 over the command line.

Two smaller hypotheses were measured and are false, so they do not need retrying:

- `mmap_size=256MB` alone: 64.4 ms against 64.8, no difference. 1,949 `pread` calls appear in `strace`
  and look expensive, but `strace` adds about 20 microseconds per syscall, so that figure is the tracer.
- `wal_autocheckpoint=8192` alone: 62.9 ms against 62.6, no difference.

**A measurement of a binary across a mount boundary measures the mount.** Every figure in this section
is taken with both binaries copied into the same directory, and that directory is the container's own
filesystem rather than the bind-mounted working copy. The first attempt at the pragma above compared a
binary in `/tmp` against one in the working tree and read a 2.5x difference that belonged entirely to
the mount: the same code, copied, read 55 ms.

The token test drove one real change, which is in the tree: `store::vacuum` runs `VACUUM` and then
`PRAGMA wal_checkpoint(TRUNCATE)` as one operation, so `remote` clear-token no longer depends on the
close-time checkpoint to make the bytes disappear. Verified both ways: with the checkpoint inside
`vacuum` the test passes, and with that one line removed it fails with `the token is NULL in the table
but still on disk`.

## Why `status` at 100,000 files is over its budget

`status` on a 100,000-file tree took 175 to 190 ms here against a 150 ms budget. The committed tree was
the wall, and it was not the Rust allocation:

```
measured in sqlite3 alone, no gesta code in the path
SELECT count(*)   FROM branch_tree WHERE branch='main'       87 ms
SELECT path       FROM branch_tree WHERE branch='main'      106 ms
SELECT path, hash FROM branch_tree WHERE branch='main' ORDER BY path   148 ms
```

`branch_tree` is a recursive CTE that walks the branch's tree chain, materialises the candidates, ranks
them with `ROW_NUMBER() OVER (PARTITION BY branch, path ORDER BY depth)` and sorts into a temp B-tree.
None of that is needed to answer the question. Each tree in the chain lists its own paths in order, and
the newest tree that names a path is the one that decides it: that is what the ranking computes, and it
is a merge away.

`committed_tree_sorted` now walks the branch's chain shallowest first, reads one list per tree, and
merges them in a single pass: the shallowest tree that names a path decides it, and a tombstone drops
the path. That is the answer the ranking gives, without sorting every candidate or ranking it. The
result vector's capacity is taken up front too, because growing from `Vec::new()` to 100,000 tuples of
two `String`s copies about 5 MB on each doubling.

Interleaved A/B on the same 100,000-file store, twenty rounds each:

```
                 min    median    p90
no capacity hint 141.0   148.8   171.2
with             118.4   125.2   134.1
```

That pair is a tree with one link, which is a tree nothing has committed on top of yet. A real branch
has a chain: eight commits on a 500-file repository is eight links. Measured on the same 100,000 files
after four commits:

```
view, chain of four    148.4 ms
merge, chain of four   131.1 ms
```

`status` at 100,000 files is therefore **125 ms on a fresh tree and 131 ms on a branch with history,
against a 150 ms budget**. How deep the chain is barely matters, because the merge is one pass and the
newer trees hold one row each: the same 100,000-file store after twelve commits, twelve links, reads
**124.7 ms**. Past 32 links the code falls through to the view, and that boundary is not one a real
store approaches: 120 commits on a small repository measured a chain of 22 links.
The wall is the working tree: walk 35 ms plus stat 39 to 46 ms, which is the cost of asking the kernel
about 100,000 files and does not go away.

That pair is the read path, not the command. Measured end to end on 12/12 against `2cdba5c`, a
100,000-file tree of two-line files read **200.5 ms** median (p10 181.8, p90 207.3) against `git status`
at **69.6 ms** (66.8 / 74.1): **2.88x**, and over the 150 ms budget. `bench/scale.py --sizes 100000`
built the tree, which is 100,000 files of 30 bytes each in 500 directories of 200, and
`bench/status_vs_git.py --rounds 21` timed the pair. The 125 and 131 ms above measure the merge path in
isolation and did not survive as an end-to-end number; `docs/limits.md` carries the command's figure.

Beyond 32 links the merge falls back to the view. That is a guard rather than a boundary anything
reaches, and the view's cost is the safer of the two when a store does.

## The numbers

500 files, one file edited per operation (measured 10/12; `commit` is `changeset create` plus
`changeset commit`, two processes, which is the shape `bench/throughput.py` drives):

```
status, 500 files clean            gesta  6.1 ms | git  1.7 ms |  3.59x slower
status, 1 file edited              gesta  6.2 ms | git  1.8 ms |  3.35x slower
diff, 1 file                       gesta  5.9 ms | git  1.6 ms |  3.70x slower
commit, 1 file                     gesta 63.0 ms | git  4.6 ms | 13.61x slower
status, right after a write        gesta  5.7 ms | (no baseline)
log, last 10                       gesta  2.1 ms | git  1.3 ms |  1.61x slower
blame, small file                  gesta  2.1 ms | git  2.0 ms |  1.06x slower
```

2000 files:

```
status, 2000 files clean           gesta  8.6 ms | git  2.6 ms |  3.25x slower
status, 1 file edited              gesta  7.9 ms | git  2.7 ms |  2.94x slower
diff, 1 file                       gesta  8.1 ms | git  2.0 ms |  4.05x slower
commit, 1 file                     gesta 70.5 ms | git  9.5 ms |  7.39x slower
status, right after a write        gesta  8.1 ms | (no baseline)
log, last 10                       gesta  2.2 ms | git  1.3 ms |  1.64x slower
blame, small file                  gesta  2.2 ms | git  2.1 ms |  1.07x slower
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

## The same day's work in a monorepo, in both tools

The question the roadmap ended with was whether this can replace git for a monorepo. `bench/monorepo.py`
answers it with one table: 20 packages, 1,000 files, the same tree and the same change for each tool,
median of three runs after a warm-up.

```
step                                     git     gesta  gesta/git
status, nothing changed                 2.2ms     34.9ms     16.07x
log, 20 entries                         1.0ms     27.6ms     27.90x
status, one file changed                4.8ms    105.4ms     21.81x
commit one changed file                 3.9ms     65.6ms     17.00x
create a branch and switch back         4.9ms    127.6ms     26.09x
```

Every one of these is a process start plus opening a SQLite store plus a check of the tree; git is a
process start plus a stat per file and a read of one packed index. On a thousand files that difference is
9 to 29 times, and no amount of care inside the commands changes it: the constant cost is in starting.

What that means for the question, without rounding it up:

- **Per operation, git is much cheaper**, and a person on a fast laptop will feel 100 ms against 5 ms on
  a `status` they run between keystrokes.
- **The operations here are not the whole day.** A day is a hundred commands, not a thousand, and it is
  dominated by reading code. Whether 100 ms per command is acceptable is a judgement about the work
  rather than a property of the tool, and the number above is what that judgement should be made on.
- **The gap is a fence, not a floor.** `bench/monorepo.py` fails if the worst ratio drifts past 45x, so a
  regression is caught; it also insists the gap stays above 3x, so the day someone closes it the bench
  says so instead of quietly passing.

## Three numbers that were measured and never written down

The roadmap asked for these to be recorded rather than acted on. Each one is a place where the answer was
"nothing more to cut here", and an unwritten "nothing to cut" gets re-measured every quarter.

**The walk is at the syscall.** `status` on 100,000 files spends its time in two system calls, not in this
code: `readdir` 29 ms and `stat` 34 ms of a 274 ms run. The rest is the fixed cost of starting and of
opening the store. There is no loop to tighten.

**`load_cache` builds a `HashMap` of 100,000 entries in 23 ms.** The map is what `known` needs, and
`known` is what turns "is this file new" into a lookup. A sorted vector was tried and was not faster; the
map is the cost of the question being asked at all.

**A one-line edit costs a 26-byte delta.** `LIMIT 24` is not slack: a delta payload for a single changed
line lands at 26 bytes, which is the smallest record the format can carry, so the probe tried 24
candidates before finding the base it needed.

**Bundle versus `--depth`, measured twice.** `clone --depth 5` fetches five changesets and still has to
carry every object the head tree names, because a depth does not delete files from a tree - it deletes
history. On a fixture of 40 commits that each add a 5 MB file, a depth-5 clone produced the same 382 MB
working tree as a full one. Depth bounds history, not content.

## A real tree, and a number that does not match the fixture

Every measurement on this page comes from fixtures this repository builds. A fixture is a tree somebody
chose the shape of, so the last thing worth adding is a tree nobody chose: a shallow clone of the Linux
kernel, 97,284 files in 6,337 directories, 2.1 GB.

```
gesta status, one file changed   7,700 - 7,904 ms   four runs
git status, same tree              102 ms           two runs
floor: walk + stat of 97,378 files in Python   245 ms
gesta log --limit 1                 20 ms
```

The floor is what any tool pays to look at the tree, and `status` is 32 times it and 77 times git. That is
the number a monorepo user would meet, and it is not in the fixture table above.

### What it is not

The same command, on trees built to test each explanation:

```
20,000 files, 1 directory                       13 ms
20,000 files, 2,000 directories                 20 ms
20,000 files, 2,000 directories, 201 .gitignore 121-132 ms
5,000 real files copied from the kernel, 76 MB   43 ms
97,284 real files (the kernel)                7,900 ms
```

If the cost were per file, 20,000 files would take about a quarter of the 97,000-file time. If it were per
directory, 2,000 directories would be slower than one. If it were file size, the 76 MB copy would be slow.
If it were ignore rules, the 201 `.gitignore` files would move the number. None of them do.

**Profiled since, and the cause has a name.** `GESTA_PROFILE=1 gesta status` on a 97,399-path store
splits the 925 ms the command took when this was first measured:

| phase | measured |
|---|---|
| the recursive `branch_tree` view | 262 ms |
| `load_cache`, 97,396 rows | 260 ms |
| the walk, 97,181 entries in 6,318 directories | 206 ms |
| `checked_out_tree`, to tell a deleted file from one never written | 189 ms |

**The fourth line is gone.** It built the whole tree the disk was last written from - 97,399 rows -
to answer a question about the three paths that were missing: was each of them on disk before, so it
was deleted, or was it never checked out here? `paths_in_tree` asks that same tree for those three
paths by primary key, and the phase measures **0 ms**. `status` goes from 995 ms to **709-727 ms** over
five runs, with the same answer (`deleted (3)`, not `not checked out`).

**The view phase in that table is what a chain merge replaced, and the walk was never the expensive
part.** Measured on a store built to the same shape - 97,181 files in 6,318 directories, one tree -
`status` reads **181.6 ms median** (min 166.6) over seven runs. So 709 to 727 ms was not the cost of
asking the kernel about 97,000 files; it was the ranking view and the cache load. The kernel store itself
is not in this container and has not been re-measured, so this page records the synthetic number and
does not claim the other one moved.

Two things had to be right for that to be safe, and the first version of it got one wrong:
`paths_in_tree` must read through `changeset_files` over the reachable changesets, exactly as
`tree_at` does, rather than through the overlay tables - a tree written before the overlay existed has
no `tree_delta` rows, and the helper answered two paths as absent that the slow function called
present. The regression test
`a_file_the_user_removed_and_one_that_never_arrived_are_not_both_deleted` caught it, and
`asking_a_tree_about_a_few_paths_matches_building_it` now pins the equivalence directly.

The figure this page used to quote, 7,900 ms, was from before the tree became a chain of overlays and
before the cache split; the command is now about 8x faster and still ~6x the 150 ms budget.

**The view is not most of it, which is the part worth knowing before choosing a fix.** `EXPLAIN QUERY
PLAN` shows it materialises `chain` (recursive), `cand` and `ranked`, with `ROW_NUMBER() OVER
(PARTITION BY branch, path)` and a temporary B-tree for the order. That looks like the expensive part.
Folding the tree by hand and re-measuring says otherwise: the view still took 228 ms, and a flat read of
`tree_entries` with the same object joins took 180 ms against 276 ms for the view. The view costs about
96 ms; the rest is reading 97,000 rows and joining each to its object, which every design pays.

`maybe_fold` only fires past `MAX_OVERLAY_DEPTH` (32), and a single 97,399-path changeset sits at depth
0, so a store built by `git import` never folds at all. That is why the view still walks it after all
this time, and it is a storage decision rather than a patch: materialising on write moves the cost
somewhere a commit pays it instead, and no measurement yet says which side is better at this size.

### Why that changes the obvious fix

The obvious fix for a slow `status` is a directory-mtime cache: stat 6,337 directories instead of 97,284
files. It would not help here, because the cost does not follow file count or directory count. Building it
first would be a change with a plausible story and no measured effect, which is the thing this file exists
to prevent.

### The first commit of a large tree, and the wall it hits

`changeset create base --commit` on the kernel tree took **114 s** and then refused, because the secret
scanner found four places that are fixtures rather than credentials:

```
drivers/platform/x86/lenovo/think-lmi.c            generic-secret-assignment
tools/testing/ktest/ktest.pl                       url-with-password
tools/testing/selftests/net/tcp_ao/lib/kconfig.c   generic-secret-assignment
tools/testing/selftests/sgx/sign_key.pem           private-key
```

The refusal is right, the message says what to add to `.gesta/secret-allowlist`, and with those four
lines in place the same commit finished in **41.4 s**. A monorepo user meets this on the first commit, so
it belongs here rather than in a troubleshooting note: 41 s for 97,000 files, and a stop at the scanner
that is a feature until the day it is your own test fixture.

## What a `status` costs now, stage by stage

Five changes came out of the profile below: an index for the ignore rules (name and suffix tables, then
anchored prefixes, then the basename rule), a cache answer for the pending-changeset check, and a lazy
checked-out tree. The kernel tree measures like this, `GESTA_PROFILE=1`, release build, warm cache:

```
walk            115 ms   (is_ignored 69, stat 30)
scan total      219 ms   (load_cache 23, walk+hash 192 including that load,
                          sort 13, writes 0, prune 8)
committed_tree   25 ms
compare          14 ms
status total  ~289-296 ms   against git's 93-100 ms, 2.95-3.0x
```

Those last two numbers are only true with the binary copied off the bind mount. Running
`target/release/gesta` straight from `/work` - a Docker bind mount onto the Windows host - adds 36 to
45 ms per invocation before a line of the program runs: measured on the same two trees, `status` at
100,000 files took 217.7 ms from the mount and 181.9 ms from `/tmp`, and on the kernel tree 337.0
against 292.3. Every wall-clock figure in this file was taken from a copy in `/tmp`; a stage timing
printed by `GESTA_PROFILE` is measured inside the process and is unaffected.

The sort is 13 ms of that scan and was invisible until the profile line was read carefully: the timer
labelled "cache writes" was placed after the sort, so the sort's time was printed as a write that had
not happened. Both numbers are separate now, and the write is 0 ms for 0 rows, which is what a clean
`status` should cost.

The three stages that were removed rather than optimised, because they answered a question nobody had
asked on that run:

| what | cost | why it went |
|---|---|---|
| the ordered ignore loop | 2,113 ms | every pattern for every entry; now a table lookup and eight ordered patterns |
| re-hashing every pending changeset's files | 1,600 MB per changeset | the stat cache already holds the hash |
| `tree_at` of the checked-out tree | 168 ms | only needed when a tracked path is missing, which a clean tree never is |

### A watcher removes the walk

`gesta watch` records changed paths in `.gesta/watch/journal` and does not hash them. Linux uses
inotify; Windows and macOS use `notify` (ReadDirectoryChangesW and FSEvents) and write the same
journal, so `status` takes the same shortcut on all three platforms. A directory create, delete or
rename is recorded as `!` and forces one full scan, because the files inside it cannot be named
reliably from the event alone.
`status`, `status --json` and `diff` read that journal when the watcher is alive, re-state and re-hash
only those paths, and answer the rest from `worktree_cache`. The journal is append-only and shared
through an OS file lock (`flock` on Unix, `LockFileEx` on Windows); the offset moves only after the
cache is written, so a status that dies replays its
batch rather than losing it. A directory event or an inotify queue overflow is not trusted to the
journal and runs the full scan, because children created in one burst can predate the watch.

Measured on 30,000 files, `bench/watch_status.py`, interleaved:

```
status, watcher running    gesta 41.8 ms | git 23.0 ms | 1.82x
```

A clean `status` without a watcher on 100,000 files is a **209.5 ms median** on 10/12 (three bench runs,
minimums 193.3, 196.2 and 180.1 ms) against git's 53 ms; the worktree-cache read and the committed-tree
read run concurrently with the walk. The 149 ms this sentence used to carry was measured on 06/12, and
the same fixture on the same container now reads 200-210 ms, which is over the 150 ms budget - see
`docs/limits.md`. The watcher
is what removes that, and it has to be running in the tree that is being edited. Cold `status`, and
`commit`/`merge` paths that must not risk a missed event, keep the full scan.

The next thing to change is the shape of the cache, and the size of the prize is measured rather than
assumed: `cargo run --release --example cache_shape` reads the same 100,000 records three ways.

```
sqlite rows into owned map   17.3 ms
flat file, owned map          7.3 ms
flat file, borrowed map       5.6 ms
```

`status` does two of those SQLite reads per run - `worktree_cache` and `branch_tree` - so a flat file is
worth about 20 ms of a 180 ms command, and a borrowed one a little more. The example is the harness the
rewrite should be judged against.

Experiments that measured **nothing**, kept here so they are not repeated:

- **The branch tree, materialised.** `bench/tree_read_shape.py` replaces the view with a table of
  the same `(branch, path, hash)` shape on a 100,000-file store, and runs both alternately. `status`
  was 212-216 ms warm and 216-224 ms cold on the view against 209-213 and 213-218 on the table,
  which is the noise floor of this box. The app's own `committed_tree_sorted` mark is 29-30 ms
  either way, so the join was never the cost; what is left is building 100,000 owned pairs, which
  both shapes pay. The table costs 23% more store (53.9 MB against 43.7 MB). Not shipped.
- **Object hashes as 32-byte blobs.** On the same store, rewriting `objects.hash` to a `BLOB` and
  indexing `substr(hash, 1, 16)` shrinks the database by 12.5% (38.3 MB against 43.7 MB), and the
  read path refuses it outright: `status` exits 1 with `Invalid column type Blob at index: 1, name:
  hash`. That is a storage change with a repo-wide reader rewrite attached - `status`, `ls`, `diff`,
  `fsck`, `log`, `blame`, the git bridge, every sidecar file name - and it does not make `status`
  faster, because the name still has to be produced. Not shipped.
- **The ignore index on a synthetic tree.** 306.9 ms against 334.3 ms, thrown away, and the conclusion
  "the matcher is not the cost" was written into a PR before the fixture was checked. The fixture put
  `.gitignore` files in subdirectories; the walk reads them from the repository root only, so only eight
  patterns were in play. On the real tree, where 114 are, the same index is a 3.6x win.
- **Suffix buckets.** Bucketing the 42 `*.ext` rules by the name's last byte cut the measured
  `is_ignored` share but changed nothing end to end: 281.3 ms against 282.9 ms, eight interleaved runs
  each, twice. Not shipped.

One caveat on every number in this file: this container's timings move by up to 25 % between sessions.
Only interleaved medians from one session can be compared, which is why the ratio to git is quoted beside
each absolute figure.

## A profile of the 7,900 ms, and the number it contradicts

The marks below are `eprintln!` probes inside `diff_worktree`, on the kernel tree, release build,
`GESTA_PROFILE=1`:

```
open_repo            8 ms
ignore rules         1 ms
sparse scope         1 ms
committed tree      23 ms
attributes          88 ms
scan              3,300 ms      cached 97,066, rehashed 106, unreadable 0
compare            +20 ms
subrepository set   +0 ms
absent loop         +11 ms
drop of the maps    +16 ms
total              7,900 ms
```

Two things are wrong with that table, and both are useful.

**The scan says the cache worked, and the syscalls say the files were read anyway.**
`strace -c` on the same run:

```
statx    388,803     read   582,888     fcntl  583,106
openat   297,850     close  297,846     fstat  297,875
futex          1 (blocked 1.9 s)
```

The tree has 97,284 files. The scan reports 97,066 cache hits and 106 re-hashes, and the process still
opens every file three times and reads each one twice. On a 100,000-file fixture the same command issues
100,007 `statx` and **no opens at all**, in 273 ms. So the cache decision is right and something outside
that decision pays for the tree.

**The phases account for 3.3 s of 7.9 s.** The remaining 4.5 s does not sit between two marks that
bracket real work: the last phase mark and the caller's total differ by 4,481 ms with nothing but an
`eprintln!` between them. The syscall profile explains where it goes - the opens are spread across the
whole run, not concentrated in a phase - but attributing it needs one more step, and that step is
recorded rather than guessed:

- count calls to `hash_file` and `read_bytes` per run, which tells whether the opens are the binary
  branch of the scan;
- build a fixture that adds one property at a time from the kernel tree (executable bits, `.gitattributes`,
  `.gitignore` in 2,000 directories, symlinks) and watch `openat` rather than wall time, because wall time
  hid this on a 20,000-file tree.

Until then the honest statement is: **the scan reports a cache hit for 99.8 percent of the tree and still
reads it**, and 4.5 s of the 7.9 s is escaped from the phase marks.

## Which number belongs to which tree

This page now carries five different `status` times, and each one is the answer to a different question.
A number copied out of this page without its tree is not a measurement, so they are listed together:

```
   7,900 ms   Linux kernel worktree, 97,284 files, 6,337 dirs, 2.1 GB      this host, 02/12
     340 ms   synthetic, 100,000 files, 10,000 dirs, 100 MB               this host, 02/12
      20 ms   synthetic, 20,000 files, 2,000 dirs                         this host, 02/12
      13 ms   synthetic, 20,000 files, one dir                            this host, 02/12
      43 ms   5,000 real files copied from the kernel, 76 MB              this host, 02/12
     171 ms   5,000 files of 400 KB, 2 GB of content                      this host, 02/12
      12 ms   100 files of 10 MB, 1 GB, warm cache                        this host, 02/12
    38.7 ms   clean tree, Docker Desktop on Windows (WSL2 backend)        second machine
     7.3 ms   clean tree, Linux, same binary                              second machine
    34.9 ms   monorepo fixture, 1,000 files in 20 packages                monorepo page
```

Two rules follow from the table, and both have already cost time here:

- **The tree is part of the number.** 340 ms at 100,000 files and 7,900 ms at 97,000 files are both
  correct, and neither is the other's error bar.
- **The host is part of the number.** On a clean tree, the same binary reports 38.7 ms under Docker
  Desktop and 7.3 ms on Linux, while git reports 1.6 and 3.7 ms. The ratio between the tools moves by a
  factor of four between two machines that run the same code.

## The curve, and what the shape of it rules out

Four more trees, each a prefix of the kernel worktree copied whole, same machine, fresh store each:

```
files    bytes     status
10,000     90 MB    400 ms
40,000    350 MB  1,390 ms
60,000    539 MB  2,000 ms
80,000    893 MB  2,780 ms
97,284   2,100 MB  7,900 ms
```

Two readings of that table are wrong and the fixtures say so.

**It is not the bytes.** 2,000 files of 100 KB of text, 231 MB, `status` 33 ms. 5,000 files of 400 KB of
binary, 2 GB, 99 ms. A tree that reads its content cannot spend 33 ms on 231 MB and 7,900 ms on 2.1 GB.

**It is not the file count either.** 100,000 synthetic files of one line, 100 MB, `status` 340 ms, which is
3.4 microseconds per file. The kernel tree spends 81 microseconds per file, twenty-four times more, and the
difference is not the content because nothing reads it.

What is left, and what the fixtures separate:

```
5,000 files in 100 directories, short paths     112 ms   22 us/file
2,000 files in  40 directories, short paths      33 ms   16 us/file
60,000 files in ~4,000 directories, deep paths  2,000 ms  33 us/file
97,284 files in 6,337 directories, deep paths   7,900 ms  81 us/file
```

Per-file cost grows with the tree's depth and with its path lengths, not with what the files hold. That is
the signature of work done per path component: the sparse-scope check, the ignore-rule walk down the
directories, and the committed-tree lookup each take the path string, and the kernel's paths average
sixty characters over six levels.

This is a hypothesis with a measurement behind it, not a located cause. The next step is small and named:
instrument the three calls inside the per-file loop in `diff_worktree` (`scope.contains`, the ignore
match, `committed.get`) and see which one carries the 81 microseconds.

## The walk is the time, and the ignore matcher is why

Phase marks inside `status` on the kernel tree put the cost in one place:

```
open_repo        8 ms
ignore rules     1 ms
sparse scope     1 ms
committed tree  23 ms
attributes      88 ms
walk         3,127 ms   for 97,172 paths
per-file loop   41 ms
```

The walk is 40 percent of the command and the loop that compares hashes is 41 ms. Two experiments say
what inside the walk costs.

**Delete the ignore files and it disappears.** The same tree, 59,505 paths, with its 375 `.gitignore`
files removed:

```
with .gitignore files     2,538 ms
without them                 61 ms      41x
```

**Skip the ordered matcher and most of it disappears.** The rule set loaded from those files is small -
129 patterns - but 13 of them are negations, and a negation forces every entry through the ordered
matcher instead of the name and suffix tables:

```
ordered matcher runs    2,898 ms
skipped (probe only)      629 ms      4.6x
```

So the cost is 129 pattern matches per entry, and the patterns are the common shapes: `*.o`, `*.tmp`,
`.*`, `.git/`. Three changes were made in the matcher: the plain-name table is a `HashSet` instead of a
linear scan, the list of patterns the tables cannot answer is decided once at load instead of being
recomputed per entry, and the prefix matcher walks separators in place instead of allocating two vectors
per call. Together they take the walk from 3,127 ms to 2,832 ms - nine percent. The remaining factor is
in `match_text` itself.

The next step is a shape change, not another micro-optimisation: match a single-segment pattern against
the file name before anything else, and index directory-only rules by their first literal segment, the
way git's rule list is consulted per directory level rather than as one flat ordered list.
