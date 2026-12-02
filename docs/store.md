# What lives in `.gesta/`

A repository is one directory and three files. Knowing which is which decides what to back up, what to
copy between machines, and what is safe to delete.

Measured on a fresh repository with one changeset, then after `remote token add` and `hook install`:

```
.gesta/gesta.db      244 KB   the repository's index: objects, changesets, branches, tags
.gesta/objects/              objects of 4 MiB or more, one file each
.gesta/audit.log       4 KB   what the tool was asked to do
.gesta/auth          0600     tokens for remotes, once one is added
.gesta/hooks/                hook scripts, once one is installed
```

## `gesta.db` holds the index, and objects below 4 MiB

Changesets, branches, tags, the working-tree cache and the blame index are in this SQLite file - 25
tables. Small objects are in it too, as rows; anything at or above **4 MiB** is written beside it in
`.gesta/objects/`, one file per object, with the row keeping the name and size. That limit is
`INLINE_LIMIT` in `src/store/sidecar.rs`.

Measured, one store per size:

```
1 KB, 64 KB, 100 KB, 1 MB, 4 MB    db only; .gesta/objects/ holds no files
5 MB, 8 MB, 16 MB                  .gesta/objects/ holds one file each; db stays about 0.2 MB
20 objects of 5 MB                 .gesta/objects/ 95 MB; db 0.2 MB
```

An attribute rule overrides the threshold in both directions: `large` sends a small body out, `-large`
keeps a big one in. So `.gesta/objects/` is not "the big store" and `gesta.db` is not "the small one";
the rule decides, and the default is 4 MiB.

**A backup of the store is the directory, not the file.** An earlier version of this page said
`gesta.db` alone was the whole repository. That was measured on a fixture whose files were all small,
and it is wrong for any repository holding a file of 4 MiB or more.

The tables that matter most:

```
objects            content, by hash
changesets         one row per changeset, pending or in history
changeset_files    what each changeset changed
branches           name -> the changeset at its head
branch_tree        the flat tree each branch head describes
blame_ranges       this store's own index for `blame`
worktree_cache     what the last scan saw, and its stat information
```

The rest - `deltas`, `object_groups`, `snapshot_objects`, `subrepos`, `shallow_roots` - are how the
store packs and shares content. `operations`, `stashes`, `rebase`, `bisect` and `approvals` are state for
the commands that keep it.

## `audit.log` is not the repository

It records what was asked of the tool. It does not hold content, and losing it does not lose a commit.
It grows by one line per command that changes something, which is why it is 4 KB while the database is
244 KB after a single changeset.

## `auth` holds secrets

Written `0600`, one record per remote. It is the one file in the store that must not be copied into a
backup that leaves the machine. `gesta remote token` manages it; nothing else should read it.

## `hooks/` holds programs

Each hook is a file the tool runs. `gesta hook install` writes one atomically - a temp file in the same
directory, then a rename - so a reader sees the old program or the new one, never half of either.

## What to back up

- **The repository**: the whole `.gesta/` directory. `gesta.db` alone loses every object of 4 MiB or
  more, which in a repository of images or archives is all of its content.
- **What a reader needs to reproduce it**: `audit.log` adds the sequence of operations.
- **Never into a shared backup**: `auth`.

`gesta backup` and `gesta verify-backup` exist for the encrypted case and are described in
`docs/backup.md`; this page is about what is in the directory, not how to protect it.

## What there is not

No `index`: a changeset is a snapshot, not something staged - see `docs/model.md`. No lock file in the store directory: concurrency is SQLite's
job, described in `docs/concurrency.md`.

## What a full check costs

`fsck` on the kernel store, the largest one this project has built: 583 MB database, 96,507 objects,
97,172 tracked files.

```
fsck   1.4 s   "repository is consistent (96507 object(s), 0 orphan(s))"
```

`[1.4 s]` is the existence check: it walks the object table and asks whether every referenced object
is there. It does not re-hash the contents, so it is not the number to quote for "the store is
intact". Re-hashing is the separate, slower mode; the point of this line is that the cheap check is
cheap enough to run before every push and the expensive one is not. The upgrade plan carried a worry
that even the existence check at this size would take minutes, which would have forced a nightly job;
at 1.4 s for 96,507 objects that worry was about a cost that is not there.
