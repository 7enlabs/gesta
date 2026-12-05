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
zencli/gesta      370 of   510 refs are refs/pull/*  (73%)   32 KB of ls-remote output
jquery/jquery   5,286 of 5,465 refs are refs/pull/*  (97%)  325 KB
```

The numbers in this paragraph used to read "177 of 245 refs, 89 KB", which matched neither repository
when it was checked. A count in prose rots when the next pull request opens, so the shape is what is
claimed here and the exact figures are dated. `git import --pulls N` takes N pull refs as branches when
a caller asks for them; fetching a PR for review without pushing is still not a workflow gesta
supports.

**Your repository lives under `build/`, `dist/`, `target/`, `node_modules/`, `.venv/`, `venv/` or
`__pycache__/` and you need those files versioned.** The walk steps over those directories as
conventions. A hand-written file that lives in one of them is never committed, and `status` answers
"working tree clean":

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
path inside it - but the commit side still skips them, and naming a path does not help there.

**You expect `pull` to leave untouched files alone.** `materialise` skips a file whose bytes are already
on disk, so a pull with nothing new writes nothing. A pull that actually merges still touches every
file in the tree: measured on 200 files, 200/200 ended with fresh mtimes while 199 of them had identical
content.

**You need a fetch that does not touch the working tree.** `gesta remote pull` is the only path; there is
no `fetch` that updates remote-tracking state and leaves the checkout alone. `git fetch` is the tool for
that today.

## Costs, measured

**Connections.** `serve` holds 128 connections at once. Past that a request is answered `503` rather
than queued, and the socket is reaped if the client never sends a request:

```
0 idle sockets     200
126 idle sockets   200
130 idle sockets   503
closing them       200 again
```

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

**Speed at 100,000 files.** `status` spends about 300 ms of real work against a 150 ms budget: scan 142
ms, `tree_at` 81 ms, `committed_tree` 33 ms. `rebuild_blame` takes 628 s, 93% of it during import.
`serve` handles bundles on one connection at a time.

**Tokens.** Driving gesta costs about 1.14x the tokens of driving git for the same three tasks, 6 attempts
each, every one solved; on the attempts that never hit an empty reply it is 0.68x. The row used to read
3.41x, which was measured on a run where the free model answered nothing on five turns for both tools and
the retries were charged to gesta. `bench/harness/tool_ab.py` now records every command and reply, so the
next number can be argued about instead of assumed.

## What is deliberately missing

**`git notes` are read-only in practice.** The command exists (`gesta notes <changeset>`), but notes are
annotation, not a second commit.

**Tags are not signed.** Changesets are. A signed tag was never a feature; `verify` checks a changeset's
signature and the files it names, and that check exists because an unsigned tag claims nothing.

**The object ceiling is 512 MB.** A single file larger than that cannot be committed. LFS pointers and a
separate store exist for large content; see `docs/lfs.md`.

## The rule this page follows

If a limitation stops being true, the number beside it gets re-measured and the sentence goes. A limits
page that is out of date is worse than none, because it teaches a reader to skip the true parts too.

## A repository the size of the Linux kernel, measured end to end

The largest repository available here is a shallow clone of the Linux kernel: 97,390 files, 2.1 GB of
working tree, 301 MB of `.git`, one commit.

```
git clone --depth 1 https://github.com/torvalds/linux   65.8 s   301 MB .git
gesta git import into a new store                       77.8 s   761 MB store, 96,719 objects
gesta fsck                                               0.5 s   consistency, 0 orphan(s)
gesta status                                             0.1 s
```

`git import` reads the whole tree once and writes one changeset with 97,390 path changes. The store is
761 MB, of which 329 MB is in `.gesta/objects/` - most files are small enough to stay in the database,
which is why the sidecar directory is smaller than the tree it holds.

### The wall, and its two names

Cloning that store back out does not work with the built-in ceilings:

```
remote clone, defaults            fails  a compressed object inflates past 1073741824 bytes
GESTA_MAX_INFLATED_BYTES=4GiB     fails  decompressing this object would hold more than 2147483648 bytes
both raised (4 GiB / 6 GiB)     141.2 s  2,302 MB destination, 97,391 files, 1 changeset
```

Neither refusal is about corruption, and both are worded as though it were: the first is the 1 GiB
per-object ceiling, the second the 2 GiB budget shared by every inflation in flight. A bundle carrying a
large repository's whole history is one compression stream, so a legitimate clone trips both.

Both are now readable from the environment and named in the message:

```
GESTA_MAX_INFLATED_BYTES         default 1 GiB
GESTA_MAX_INFLATED_TOTAL_BYTES   default 2 GiB
```

They are a defence against a decompression bomb: 128 connections times 1 GiB is 128 GiB from 128 small
uploads. Do not raise them on a server other people can reach; raise them on the client that is cloning
its own store, which is the case measured above.

### What is still not done

Ten gigabytes was not measured. The wall is now a number that can be moved rather than an unexplained
refusal, but a clone of that size still arrives as one bundle in one response, and the honest fix is to
send it in parts. Until then, a repository much past two gigabytes will need the ceilings raised to
match its size, and enough memory to hold the decompressed bundle.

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
- **A clone costs the store plus the worktree.** 1 GB of content became 2.1 GB on disk, because the
  clone copies the objects and then materialises the files. There is no hardlink or shared-object
  path in `remote clone` yet.
- **Identical files are stored once.** A separate run of 100 files holding *the same* 10 MB blob stored
  10.8 MB, not 1 GB: the object store deduplicates by content hash, and the saving is exact.
