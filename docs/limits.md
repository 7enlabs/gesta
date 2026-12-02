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

**You need `refs/pull/*`.** They are skipped on purpose: 177 of 245 refs in a real repository were
`refs/pull/*`, and listing them produced 89 KB of output. Fetching a PR for review without pushing is
not a workflow gesta supports today.

**Your repository lives under `build/`, `dist/`, `target/`, `node_modules/`, `.venv/`, `venv/` or
`__pycache__/` and you need those files versioned.** The walk steps over those directories as
conventions. A hand-written file that lives in one of them is never committed, and `status` answers
"working tree clean":

```
$ mkdir -p build && echo '# a real source file' > build/Makefile
$ gesta status                      # working tree clean (1 files tracked)
$ gesta changeset create x --commit # 1 file(s): only the files outside build/
```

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

**Disk.** Deleting a branch does not reclaim its objects: measured at 400 objects before and after,
`fsck` consistent both times. A repository that creates and discards branches grows.

**Speed at 100,000 files.** `status` spends about 300 ms of real work against a 150 ms budget: scan 142
ms, `tree_at` 81 ms, `committed_tree` 33 ms. `rebuild_blame` takes 628 s, 93% of it during import.
`serve` handles bundles on one connection at a time.

**Tokens.** Driving gesta costs about 3.41x the tokens of driving git for the same task, down from 7.82x.
The remaining gap is turns, not words: a merge task takes four round trips against git's two.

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
