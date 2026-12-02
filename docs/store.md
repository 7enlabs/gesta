# What lives in `.gesta/`

A repository is one directory and three files. Knowing which is which decides what to back up, what to
copy between machines, and what is safe to delete.

Measured on a fresh repository with one changeset, then after `remote token add` and `hook install`:

```
.gesta/gesta.db      244 KB   the repository
.gesta/audit.log       4 KB   what the tool was asked to do
.gesta/auth          0600     tokens for remotes, once one is added
.gesta/hooks/                hook scripts, once one is installed
```

## `gesta.db` is the repository

Objects, changesets, branches, tags, the working-tree cache and the blame index are all in this one
SQLite file - 25 tables, and no `objects/` directory beside it. A store is copied or backed up as a
single file, and `gesta fsck` reads it the way a reader would.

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

- **The repository**: `gesta.db`. That is the whole of it.
- **What a reader needs to reproduce it**: `audit.log` adds the sequence of operations.
- **Never into a shared backup**: `auth`.

`gesta backup` and `gesta verify-backup` exist for the encrypted case and are described in
`docs/backup.md`; this page is about what is in the directory, not how to protect it.

## What there is not

No `objects/` directory: content lives in the database. No `index`: a changeset is a snapshot, not
something staged - see `docs/model.md`. No lock file in the store directory: concurrency is SQLite's
job, described in `docs/concurrency.md`.
