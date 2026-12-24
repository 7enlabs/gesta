# Moving a repository off git

The rehearsal fixture in `bench/gate.py` covers a divergent branch, an annotated tag and a merge
commit; the gate compares ref targets and every parent edge after import/export. It does not replace
a rehearsal on your repository or prove forge pull-request metadata migrates.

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

Compare the count, messages and tags. Do not compare a native Gesta changeset id with a Git SHA: they are different identifiers. An import records the original Git commit in `git_commit`; an export can preserve the Git commit id only when the exported commit object graph remains byte-identical. If Gesta-native changes or graph rewrites alter the object, expect a new Git SHA and verify the exported tree, parents, author, message and tags instead.

## 5. Then stop

Once `fsck`, `log` and `tag --list` agree with git, and a clone from the new remote checks out, the git
copy is a backup rather than a tool. Keep it read-only for a release cycle; delete it after that, or
archive it.

## Compatibility matrix

| Git capability | Gesta status | Migration rule |
|---|---|---|
| Commits, branches, tags | import/export supported | run `fsck`, compare graph metadata and verify tags |
| Git commit SHA | preserved only for byte-identical exported commit objects | never compare it to a native Gesta changeset id |
| Working-tree staging/index | different model | treat a changeset as a snapshot; do not expect index semantics |
| Hooks | separate `.gesta/hooks` mechanism | install and review hooks again; Git hooks do not migrate |
| LFS and submodules | supported paths have separate contracts | test real LFS pointers/locks and submodule gitlinks before cutover |
| `refs/pull/*` | not imported by default | import only the required pull refs and keep forge review as a separate workflow |
| Sparse checkout push | limited by design | test the exact sparse workflow; do not assume Git parity |

## Safe cutover gate

Keep the original Git repository read-only until a complete rehearsal passes: import, `fsck`, branch/tag comparison, attach or clone, commit, merge, push, CI, release export and restore from backup. Record the Git source SHA, Gesta head, exported Git head, file-tree digest and unresolved differences. Delete or archive the Git source only after one release cycle with the recorded rollback available.


Step 1 makes a new directory. A checkout that is already in use does not want a new directory, and
does not want its files touched: `attach` imports the `.git` beside it and leaves the tree alone.

```bash
cd /path/to/working/checkout
gesta attach .
```

```text
attached /path/to/working/checkout to /path/to/working/checkout/.gesta
1 commit(s), 1 branch(es), 5001 file(s), 0 already present
branch: master
commits made here are written back to .git
```

What the next command proves:

- `git status --porcelain` prints nothing, so no file was rewritten. The 5,001 files were read, not
  written. On 12/12 that import took 527 ms median over three repositories of 5,000 files.
- `git log` still shows the history it showed before.
- `gesta status` sees the same tree, and `gesta commit` writes the new commit into `.git` as it
  lands, so `git log` shows it too, with the imported commit as its parent. `git fsck --strict` is
  silent afterwards.

Running it again is safe and is how new git commits arrive: the second run on the same checkout
printed `0 commit(s), 1 branch(es), 0 file(s), 1 already present`, because it compares the head it
imported with the one `.git` has now. A store holds one working tree, so `.gesta` beside `.git` is
one repository and not a way to attach several. Detach by deleting `.gesta/` and the `.gesta/` line
`attach` added to `.git/info/exclude`.

## What does not migrate

- **`refs/pull/*`.** The majority of refs on a hosted repository: 370 of 510 on `7enlabs/gesta` and 5,286
  of 5,465 on `jquery/jquery`, measured by `bench/ref_counts.py` on 03/12. A PR branch checked out
  locally is a normal branch and does migrate; the refs a hosting provider writes are not imported
  unless `git import --pulls N` asks for N of them.
- **Signatures.** A git commit's signature is kept: `git import` stores the headers git wrote and the
  object columns do not hold, `gpgsig` included, and `git export` writes them back, so a signed commit
  keeps its name and `git verify-commit` still answers for it. An annotated or signed tag is kept too:
  `git import` stores the raw tag object and `git export` writes it back unchanged while the commit hash
  is the same, so `git verify-tag` still answers; when the commit hash changes the tag is repointed and
  the old signature dropped. See `docs/limits.md`.
- **The index.** There is no staging area to migrate; a changeset is a snapshot. See `docs/model.md`.
- **Hooks.** A git hook in `.git/hooks` is not a gesta hook. `gesta hook install` writes its own, and the
  two are not interchangeable.

## If the import is large

`git import` reads the git repository; the time is proportional to its history. A 100,000-commit import
was measured at 7.2 s after the batch fixes. Blame no longer runs at the end: the import records the
paths whose blame is owed, and the first `blame` of a path builds that path (measured 6.5 s to 4.0 s
for 2,000 files over 12 commits, with the first `blame` at 0.04 s). Start with a copy, not the
original, so a failed import costs nothing.
