# When not to use gesta

A page that lists only advantages makes the reader find the disadvantages themselves, and then distrust
everything else. This one lists what gesta does not do, what it costs, and where git is the better tool
for the job.

Every number here was measured. The command that produced it sits beside it, so a reader can re-run the
measurement rather than trusting this page.

## Choose git instead when

**You need every git feature, not a subset.** gesta speaks the git object format, imports a git
repository, and serves the smart HTTP protocol, but it is not a drop-in replacement. `docs/git-parity.md`
counts what exists; 24 of its commands have no git namesake, and several git commands have no gesta
namesake either.

**You need `refs/pull/*`.** They are the majority of the refs a hosting provider writes, and listing
them is the reason `git import` skips them. Measured on 03/12 by `bench/ref_counts.py`:

```
7enlabs/gesta      370 of   510 refs are refs/pull/*  (73%)   32 KB of ls-remote output
jquery/jquery   5,286 of 5,465 refs are refs/pull/*  (97%)  325 KB
```

The numbers in this paragraph used to read "177 of 245 refs, 89 KB", which matched neither repository
when it was checked. A count in prose rots when the next pull request opens, so the shape is what is
claimed here and the exact figures are dated. `git import --pulls N` reads N pull refs from a git
directory, and `git pull <remote> --pulls N` fetches the newest N `refs/pull/*/head` from a remote as
branches named `pull/<n>`. There is no merge button behind that branch: it is read-only review material.

**Your repository lives under `build/`, `dist/`, `target/`, `node_modules/`, `.venv/`, `venv/` or
`__pycache__/` and you need those files versioned.** The walk steps over those directories as
conventions. A default commit skips a hand-written file that lives in one of them, and `status`
answers "working tree clean":

```
$ mkdir -p build && echo '# a real source file' > build/Makefile
$ gesta status                      # working tree clean (1 files tracked)
$ gesta changeset create x --commit # 1 file(s): only the files outside build/
```
The escape hatch is a file in the store: `.gesta/track-conventions` present means the walk descends into
every convention directory, `status` lists what is there, and `commit` stores it. It is a file rather than
a flag because the answer belongs to the repository: a service whose Dockerfile is generated into
`build/` wants it tracked, and a Rust project that regenerates `target/` does not.
`bench/track_conventions.py` checks both halves - invisible without the file, committed and readable
with it - because a switch that only works in one direction is worse than none.


Since this was found, `clean --ignored` refuses to delete into a convention directory unless you name a
path inside it. `changeset create --path build/Makefile` now descends into that one convention
directory, so an explicit path is committed; a path is not a request to scan every convention, and
`target/` or `node_modules/` stay out unless named.

**And the refusal names the skip.** A repository holding only `node_modules/pkg/index.js` used to
answer `nothing to snapshot: working tree matches branch main` - true, and useless to a person who
just wrote that file. The skip was mentioned only by `status`, a command they had no reason to run.
The message now reads:

```
$ gesta changeset create one
gesta: nothing to snapshot: working tree matches branch main, and node_modules was not read
because convention directories are skipped. If the change is inside one, name it:
`gesta changeset create <message> --path <that/path>`
```

The exit status was already 1 and stays 1; what changed is that the refusal says which directory was
not read and which command records a path from it. A repository with nothing changed and no
convention directory to blame still gets the short sentence, because naming a skip that did not
happen would be worse than saying less.

**You expect `pull` to leave untouched files alone.** Both `materialise` and `restore_worktree` skip a
path whose bytes already match, so a pull with nothing new writes nothing and a merge writes only the
paths whose content changed. Measured on 200 files: `restore .` on a clean tree reports `0 file(s)`
written; before this change it rewrote all 200 and gave every one a fresh mtime.

**You need a fetch that does not touch the working tree.** `gesta remote fetch` downloads a branch
without writing the checkout; `gesta remote pull` is the path that fetches and merges. `git fetch` is
still the tool when you need its remote-tracking refs and every git remote shape.

## Costs, measured

**Connections.** `serve` holds 128 connections at once by default. Past that a request is answered
`503` rather than queued, and the socket is reaped if the client never sends a request:

```
0 idle sockets     200
126 idle sockets   200
130 idle sockets   503
closing them       200 again
```

`GESTA_MAX_CONNECTIONS` names a different ceiling: it is read at startup, and it exists because the
number a deployment needs depends on how long its requests run, which this code cannot know. A value
that is absent, zero or unparseable keeps 128. `/v1/metrics` reports the ceiling actually in force as
`max_connections`, so the number a server is enforcing can be read rather than assumed.

A thousand idle connections cost about 9 MB of resident memory and turn every request into `503` until
they are reaped, which is the trade a fixed ceiling makes - see `bench/connection_ceiling.py`.

**Memory.** The server accepts bodies up to 512 MB per object and decompresses with a global ceiling of
1 GiB across every object in flight. One 1.5 MB zlib stream that expands to 1536 MB is refused, and three
at once peak at about 2 GB RSS rather than 3 GB:

```
3 x (1.5 MB expanding to 1536 MB) posted to /v1/bundle
  before the ceiling    peak RSS 3078 MB
  after                 peak RSS 2019 MB
```

**Streamed uploads.** A body sent to `POST /v1/bundle/stream` is written to a temporary file as it
arrives, so the 512 MB body cap and the 1 GiB in-flight budget do not apply to it; the guard is 64 GiB
of disk, not RAM. `clone`, `pull` and `fetch` take the matching read route, `GET /v1/bundle/stream`, so
the client writes the bundle straight to a file. Measured with a 126.9 MB bundle: the receiving server's
peak RSS was **13.7 MB**, where holding the body would have cost at least its size. The temporary file is
removed after the bundle is applied.

**Disk.** Deleting a branch reclaims the history only that branch held. Measured with an 8 MB body on
its own branch: `.gesta` went from **16.3 MiB to 0.3 MiB**, chunk files from 64 to 0, `fsck` consistent.
The changesets no branch, tag, remote ref, pending snapshot, bisect or rebase can reach are deleted
before the object sweep. The one cost: `undo` cannot restore that branch afterwards, and it says so
instead of writing a head with no changeset behind it.

**Speed at 100,000 files.** `status` measured a **200.5 ms median** (p10 181.8, p90 207.3 over 21
interleaved rounds) against `git status` at **69.6 ms** (66.8 / 74.1), **2.88x**, on 12/12 against
`2cdba5c`. The tree was 100,000 two-line files of 30 bytes each in 500 directories of 200, built by
`bench/scale.py --sizes 100000` and timed by `bench/status_vs_git.py --rounds 21`, so the shape travels
with the number. That is **over the 150 ms budget**, and the row in `bench/thresholds.py` records it as
over. The figure this sentence carried before was 209.5 ms on 10/12, so the change is drift rather than
work, and before that 149.0 ms on 06/12, which the same fixture and container did not reproduce. The
worktree-cache read and the committed-tree read still run on separate SQLite connections while the walk
stats the tree.
`GESTA_PROFILE=1` reports the individual pieces: 30.9 ms fixed cost, 143.8 ms building `ls` over the tree
(the 100,000-entry map plus 100,000 printed lines), 30.0 ms database and the rest, and 6 ms sorting. The
walk cannot be isolated by subtraction: deleting the worktree makes every path missing, so that run pays
the largest lookup, which is why the "walk and compare" line prints a negative number.
Import no longer rebuilds all blame: `bench/import_lazy_blame.py` imports 2,000
files x 12
commits in 4.0 s, and the first `blame` of one file takes 0.04 s. `serve` serves bundle requests
concurrently, and concurrent requests for the same bundle share one build through that bundle's file
lock.

**Tokens.** Driving gesta costs about 1.14x the tokens of driving git for the same three tasks, 6 attempts
each, every one solved; on the attempts that never hit an empty reply it is 0.68x. The row used to read
3.41x, which was measured on a run where the free model answered nothing on five turns for both tools and
the retries were charged to gesta. `bench/harness/tool_ab.py` now records every command and reply, so the
next number can be argued about instead of assumed.

## What is deliberately missing

**`git notes` are writable but separate.** `notes add`, `notes show` and `notes remove` attach an
annotation to a changeset without creating a second commit or changing the changeset id.

**A signed tag's signature does not travel to git.** `gesta tag v1.0 --sign` stores an Ed25519
signature over the tag's name and the changeset it resolved to, and `gesta tag v1.0 --verify` checks
it. `git export` still writes the tag as a ref pointing at the exported commit: a git lightweight tag
is a ref and has nowhere to put a signature, and writing an annotated tag object would make the
export produce a different history than the store records. So `git tag -v` in an exported repository
knows nothing about the signature; it exists in the gesta store and is checked there. Importing a
signed git tag does not bring its signature in either.

**The 512 MB limit is one HTTP body, not an object.** A local commit of a 600 MB sparse file succeeds;
objects at or above 4 MB live in `.gesta/objects` and are read through the same object API. The
`serve` streaming route accepts up to 64 GiB. The 512 MB cap applies to a single non-streaming HTTP
body, and a git client that expects an LFS pointer for large content still needs the LFS routes in
`docs/lfs.md`.

**The stdio pipe has ceilings too.** `serve --stdio` reads a push pack to end of input because the
protocol gives it no length prefix, so it stops at 512 MB, matching the non-streaming HTTP body cap.
A protocol request (wants, haves, shallow boundaries) stops at 64 MB. Both refusals name the limit
instead of growing the process until the kernel kills it.

## The rule this page follows

If a limitation stops being true, the number beside it gets re-measured and the sentence goes. A limits
page that is out of date is worse than none, because it teaches a reader to skip the true parts too.

## A repository the size of the Linux kernel, measured end to end

The largest repository available here is a shallow clone of the Linux kernel: 97,390 files, 2.1 GB of
working tree, 301 MB of `.git`, one commit.

```
git clone --depth 1 https://github.com/torvalds/linux   82.4 s   301 MB .git, 97,293 files
gesta git import into a new store                      130.0 s   476 MB store, 96,728 objects
gesta fsck                                               0.9 s   consistency, 0 orphan(s)
gesta remote clone over http                           201.5 s   2.2 GB working tree, 97,399 files
```

`git import` reads the whole tree once and writes one changeset with 97,399 path changes. The store is
476 MB - most files are small enough to stay in the database, which is why the sidecar directory is
smaller than the tree it holds.

These four numbers were re-measured on 09/12 after the tree became a chain of overlays, because the
ones this page carried were taken before that change and two of them had drifted by more than 60%.
The `remote clone` row is the one the page used to say was never measured after the streaming route
landed: 201.5 s end to end, exit 0, the clone's own `fsck` reports `96,728 object(s), 0 orphan(s)`,
and `Makefile` from the clone has the same first two lines as the original.

**The `fsck` row was 3,085 s before this measurement, and the cause was one query.** The orphan sweep
asked its reachability question in hash terms (`changeset_files` and `file_versions` are views over
tables that store numeric ids), so each of 96,728 objects made SQLite scan all 97,399 rows twice on
columns no index could serve - `EXPLAIN QUERY PLAN` read `SCAN cf` inside a correlated subquery.
Asking the same question through the numeric columns uses `idx_cf_new`, `idx_cf_old` and `idx_fv_hash`,
which have existed since #335: the plan becomes `SEARCH cf USING COVERING INDEX idx_cf_new` and the
command goes to 0.9 s. The two `NOT EXISTS` subqueries replace one `new_id = ? OR old_id = ?`, because
an `OR` across two columns cannot be served by a single index either.

### The wall, and its two names

This section was measured before the streaming read route landed. The route now writes the bundle to a
temporary file instead of holding the response in memory, so the 512 MB body cap and the 1 GiB
in-flight budget do not apply to `clone`, `pull` or `fetch`. The per-object inflation ceiling still
applies while the bundle is applied: a repository much past two gigabytes can still need
`GESTA_MAX_INFLATED_BYTES` and `GESTA_MAX_INFLATED_TOTAL_BYTES` raised. The end-to-end clone of the
kernel store has not been re-measured after that change, so the old 141 s figure is no longer quoted as
current.

Both are now readable from the environment and named in the message:

```
GESTA_MAX_INFLATED_BYTES         default 1 GiB
GESTA_MAX_INFLATED_TOTAL_BYTES   default 2 GiB
```

They are a defence against a decompression bomb: 128 connections times 1 GiB is 128 GiB from 128 small
uploads. Do not raise them on a server other people can reach; raise them on the client that is cloning
its own store, which is the case measured above.

### Ten gigabytes, measured

This section used to say ten gigabytes had not been measured. It has now, twice, on one machine with
7 GB of RAM:

```
the store        500 files, 9.9 GB of working tree, 13 GB of .gesta, 500 objects
2.5 GB clone     253 s   rc=0   250/250 files byte-identical, fsck clean
11 GB clone      ~410 s  rc=0   500/500 files byte-identical, fsck clean
```

**No ceiling had to be raised.** The note this replaces expected `GESTA_MAX_INFLATED_TOTAL_BYTES` to
bite, and it does not, because that budget bounds the bytes *in flight at once*, not the size of the
history: `InflateBudget` is claimed per object as it inflates and released on `Drop`, so a bundle of
500 objects arrives as 500 inflations of 10 MB each, never as one 11 GB allocation. The `claim` in
`src/store/objects.rs` is against `INFLATED_IN_FLIGHT`, which is exactly that. A clone that failed here
would have meant an object larger than the 2 GiB in-flight budget, not a repository larger than it.

The clone also does not need memory to hold the decompressed bundle: the streaming route writes it to a
temporary file first. Measured with `VmHWM` sampled every ten seconds across the whole 11 GB clone:
**76 MB peak, flat from the first sample to the last.** That is the number to hold this page to - not
"a few megabytes", which is what the first draft of this paragraph said before it was measured, and not
`GESTA_MAX_INFLATED_TOTAL_BYTES`, which this run never approached.

**The per-object ceiling is gone from both paths that used to hit it, and the measurements say so.**
It was a flat gigabyte, and two things were true at once: a 1.2 GiB single file cloned over HTTP without
touching it (the file is stored as 9,156 chunks of about 131 KB, so no object is near the ceiling), while
`gesta git import` of a repository holding a 1.1 GiB blob failed with "a compressed object inflates past
1073741824 bytes", because a git blob is one object and the importer read it whole.

The ceiling is now the size the object declares. The header is read first - it is a varint or a
`blob <n>\0` line ahead of the stream - and the stream then gets one byte past what it promised, so:

- a real 1.1 GiB blob imports, measured: 1 object, 1 changeset, `.gesta` 116 MB for 1.1 GiB of zeros;
- an object that declares 8 bytes and inflates to 64 KiB is refused at the ninth byte with
  "object ... declares 8 bytes and does not stop there", which is a unit test;
- a header that lies upward is bounded by the in-flight budget, which is still 2 GiB and still claimed as
  the output grows, so the refusal lands in the budget rather than in the allocator.

What remains true: both paths still hold one object in memory, so a single object of several gigabytes
needs that much RAM. `GESTA_MAX_INFLATED_TOTAL_BYTES` is what raises the budget when it does.

What is still not measured: a store past ~20 GB, where part assembly and the checkout pass, rather
than inflation, are the likely limits. Nothing here claims that works.

## A gigabyte of binaries

Every size on this page is text. Binaries behave differently in both directions, so the same three
commands were run on 100 files of 10 MB each, 1 GB of distinct random bytes:

```
commit           2.82 s
status            12 ms   (warm; 531 ms on the first run)
store     1,048,912,009 bytes   for 1,048,576,000 bytes of content
gc                0.09 s
clone             5.04 s, 2,097,451,008 bytes on disk
```

Three things worth knowing before pointing this at a media repository:

- **Incompressible content is stored at its own size.** 1.0 GB in, 1.0 GB out. The text pages of this
  document show 7x compression; a video file gets none, and a store sized by "text compresses well"
  will be wrong by that factor.
- **A clone still materialises the worktree.** A local clone hardlinks `.gesta/objects/` and
  `.gesta/chunks/`, so the store is shared rather than copied (measured: a 16 MiB store cloned to
  17.3 MB total, 1.02x), but writing the working tree still costs its content. A 1 GB tree therefore
  shows roughly the store plus one worktree in a byte count, even when the store blocks are shared.
- **Identical files are stored once.** A separate run of 100 files holding *the same* 10 MB blob stored
  10.8 MB, not 1 GB: the object store deduplicates by content hash, and the saving is exact.
