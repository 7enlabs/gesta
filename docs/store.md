# What lives in `.gesta/`

A repository is one directory and three files. Knowing which is which decides what to back up, what to
copy between machines, and what is safe to delete.

Measured on a fresh repository with one changeset, then after `remote token add` and `hook install`:

```
.gesta/gesta.db      244 KB   the repository's index: objects, changesets, branches, tags
.gesta/objects/              bodies a `.gitattributes` rule sends to a file (and old stores)
.gesta/chunks/               content-defined chunks of every body above 64 KiB, one file each
.gesta/audit.log       4 KB   what the tool was asked to do
.gesta/auth          0600     tokens for remotes, once one is added
.gesta/hooks/                hook scripts, once one is installed
```

## `gesta.db` holds the index and every body above 64 KiB

Changesets, branches, tags, the working-tree cache and the blame index are in this SQLite file - 25
tables. Bodies at or below **64 KiB** are rows, compressed when that saves bytes. Anything above it is
split into content-defined chunks (4 KiB to 128 KiB, about 16 KiB on average); each chunk is a file
under `.gesta/chunks/`, named by the hash of its uncompressed bytes, and the database keeps the
`chunks` + `file_chunks` rows with the name, size and a compressed flag. A chunk that two versions
share is stored once. The threshold is `CDC_THRESHOLD` in `src/store/objects.rs`.

The bytes are in files rather than rows because a local clone copies the database and hardlinks the
content-addressed files: a large body is then shared, not duplicated. Measured on a 32 MiB binary:
source `.gesta/` 16.4 MiB (the LCG fixture compresses), both trees after `remote clone` 16.4 MiB,
ratio **1.00x**, and the clone's database is 0.38 MiB. When the chunks were rows the same clone
doubled the body.

Chunking is why a binary edit is cheap. Measured on the release binary: a 3 MiB file with 4 KiB
changed stored 28 KiB again; a 16 MiB file with 4 KiB changed stored 72 KiB again. Before this, the
16 MiB case stored the whole 16 MiB, because anything at or above the old 4 MiB sidecar limit was
copied whole.

Measured, one store per body (`gesta.db` size, `.gesta/objects/` empty):

```
5 MB of repeated text              db 283 KB  + chunks 1.3 KB
5 MB of random bytes               db 283 KB  + chunks 5.2 MB
16 MB of random bytes              db 356 KB  + chunks 16.8 MB
```

Incompressible data costs its own size in chunk files and about 0.3 MB of rows. That is the price of
the edit property above: changing 4 KiB of a 16 MB photo stores only the chunks it touched, not the
whole photo.

`.gesta/objects/` still exists for two cases: a body at or below 64 KiB that a `.gitattributes` rule
marks `large`, and stores written by versions that copied every body of 4 MiB or more to a file. Every
reader goes through `get_object_bytes`, so both layouts are read the same way; `gc` reclaims both.

`large` also makes a git export write an LFS pointer instead of the bytes, at any size. A body of
4 MiB or more is a pointer by size whether the rule names it or not.

**A backup of the store is the directory, not the file.** An earlier version of this page said
`gesta.db` alone was the whole repository. That was measured on a fixture whose files were all small,
and it is wrong for any repository written by an older version holding a sidecar object.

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

## Where a small-file tree spends its bytes

A tree of 1,000 six-kilobyte files that share a 200-line prologue stores its content as **991 delta
objects** and 10 KB of delta payload. The database is 1.42 MB, and almost none of it is content:

```
empty schema                254 KB
objects (bodies + deltas)   225 KB
changeset_files             115 KB
file_versions               110 KB
worktree_cache              102 KB
branch_tree                  94 KB
three 64-hex hash indexes    78 KB each
```

The gap against git (7.1x on this tree) is schema density, not missing deltas: a 64-character hash is
stored in `objects`, `file_versions`, `changeset_files` (twice), `branch_tree`, `worktree_cache` and
the delta edge, and every table carries its own B-tree pages. The delta payload used to be a second
`deltas` row with the hash and base repeated and its own index - 287 KB of that 1.65 MB tree. It now
lives in the object's own row under `base_hash`, which is where the base was already named. Closing the
rest needs binary object ids and a packed metadata format, not another index.

## Encrypted store

`gesta store encrypt` converts `.gesta/gesta.db` to SQLCipher and seals every file in
`.gesta/chunks` and `.gesta/objects` under a key derived from the passphrase. The passphrase is read
from `GESTA_STORE_PASSPHRASE` for every command that opens the store; there is no flag for it, so it
stays out of the process table. `gesta store status` prints `plaintext` or `encrypted` without opening
the database, and `gesta store decrypt` reverses the conversion given the right passphrase. The
sealed file header names its own form, so a store caught between the two conversions is still
readable. A backup folds chunk files into its own file and keeps the store's ciphertext as it is.
Three things stay plain: the working tree, `gesta export`, and `.gesta/audit.log`; the key derivation
is one HMAC-SHA256 pass, which `docs/limits.md` states.

## What to back up

- **The repository**: the whole `.gesta/` directory. New stores keep every body in `gesta.db`, but an
  older store keeps bodies of 4 MiB or more in `.gesta/objects/`; copying the file alone loses them.
- **What a reader needs to reproduce it**: `audit.log` adds the sequence of operations.
- **Never into a shared backup**: `auth`.

A backup folds the chunk files into the database copy, because a backup is one file by contract; a
store with a 16 MB binary and two changesets backed up to 17.4 MB.

`gesta backup` and `gesta verify-backup` exist for the encrypted case and are described in
`docs/backup.md`; this page is about what is in the directory, not how to protect it.

## What there is not

No `index` file or staged area: a changeset is a snapshot, not something staged - see
`docs/model.md`. The one exception leaves nothing behind on disk: `changeset create --hunk PATH:N`
stores an ordinary blob holding the committed bytes with the named hunks replaced, plus a
`staged_files` row saying the path was cut on purpose, which is what the stale-snapshot guard reads.
No lock file in the store directory: concurrency is SQLite's job, described in `docs/concurrency.md`.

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
