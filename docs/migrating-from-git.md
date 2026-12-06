# Moving a repository off git

The order matters: import, check, point the remotes, and only then stop using git. Every command here
was run on a three-commit git repository before it was written down, and the output shown is what it
printed.

## 1. Import

```bash
mkdir myrepo && cd myrepo
gesta init
gesta git import /path/to/old-git-repo
```

```
branches: master
tags: v1.0
```

The branch name is git's, not gesta's: a git repository whose default branch is `master` arrives as
`master`, and gesta keeps that rather than renaming it under you. `init` also creates an empty `main`;
the imported branch is the one with a head, and it is the current branch afterwards.

## 2. Check before trusting it

```bash
gesta fsck
gesta log
gesta tag --list
```

```
repository is consistent (3 object(s), 0 orphan(s))
changeset cs3adca5a5eee6   Author: t <t@t>   Status: committed
v1.0                 cs3adca5a5eee6 2026-12-02 02:58
```

`fsck` is the one that matters: it reads the store the way a reader would and says whether every object
a changeset names is present. A repository that fails here has not migrated, whatever the import printed.

## 3. Point the remotes

```bash
gesta remote add origin <url>
gesta remote push origin
```

```
remote origin -> /srv/gesta/myrepo
pushed 3 changeset(s) of master to origin (new, 3 object(s))
```

A push with no `--branch` sends the branch you are on. That is worth stating because it was not always
true: the flag used to default to `main`, so the first push of an imported repository sent the empty
`main` that `init` creates and answered "already up to date" with exit 0. If you have an older build,
pass `--branch master` (or whatever your branch is) and check the count in the message is non-zero.

## 4. Keep git until the checks agree

Nothing gesta does writes into the git repository you imported from. It is a read-only source, so it can
stay where it is while both tools answer questions about the same history:

```bash
git -C /path/to/old-git-repo log --oneline | head
gesta log --limit 3
```

Compare the count, the messages, and the tags - not the hashes: gesta computes its own, and a changeset
id and a git SHA are different names for the same content.

## 5. Then stop

Once `fsck`, `log` and `tag --list` agree with git, and a clone from the new remote checks out, the git
copy is a backup rather than a tool. Keep it read-only for a release cycle; delete it after that, or
archive it.

## What does not migrate

- **`refs/pull/*`.** The majority of refs on a hosted repository: 370 of 510 on `7enlabs/gesta` and 5,286
  of 5,465 on `jquery/jquery`, measured by `bench/ref_counts.py` on 03/12. A PR branch checked out
  locally is a normal branch and does migrate; the refs a hosting provider writes are not imported
  unless `git import --pulls N` asks for N of them.
- **Signatures.** A git commit's GPG signature is not an object gesta verifies. Changesets are signed by
  gesta, and a tag is not signed at all - see `docs/limits.md`.
- **The index.** There is no staging area to migrate; a changeset is a snapshot. See `docs/model.md`.
- **Hooks.** A git hook in `.git/hooks` is not a gesta hook. `gesta hook install` writes its own, and the
  two are not interchangeable.

## If the import is large

`git import` reads the git repository; the time is proportional to its history. A 100,000-commit import
was measured at 7.2 s after the batch fixes. Blame no longer runs at the end: the import records the
paths whose blame is owed, and the first `blame` of a path builds that path (measured 6.5 s to 4.0 s
for 2,000 files over 12 commits, with the first `blame` at 0.04 s). Start with a copy, not the
original, so a failed import costs nothing.
