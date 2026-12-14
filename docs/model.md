# The model: three states, and one of them is not git's

gesta looks like git at the command line and does not think like it. The difference is a state git does
not have, and knowing which state a file is in answers most questions about this tool.

## The three states

| state | git's nearest word | what holds it |
|---|---|---|
| the disk | the working tree | files |
| a pending changeset | nothing | a row in `changesets`, with `status = 'pending'` |
| history | a commit | a changeset on a branch, reachable from its head |

A **changeset** is a snapshot of what the disk looked like when it was written, with a message, an
author and a list of files. Whether it is pending or in history is a property of the same row, not a
different kind of object.

That is the whole difference. git's index sits between the disk and a commit and is the thing you build
a commit from. gesta has no index: a changeset is created from the disk and committed as it stands.

## What that buys

**Work is recorded before it is history.** A changeset created by an agent is a row you can read, list
and commit later. Nothing is lost if the agent's turn ends badly, because the snapshot is already stored.

**Several pending changesets can wait at once.** Measured:

```
$ gesta changeset create first       -> cs25f2608a0b70 (1 file(s), branch main)
$ echo two > b.txt
$ gesta changeset create second      -> csc5029431fc07 (2 file(s), branch main)
$ gesta changeset list
  cs25f2608a0b70  ... first
  csc5029431fc07  ... second
```

**You can commit a prefix of the queue.** `gesta changeset apply <id>` commits every pending changeset
up to and including that one, and `gesta changeset commit <id>` commits exactly one - measured: after
committing the second of two, the first was still pending.

## What that costs

**There is no partial staging.** git's `add -p` builds a commit out of hunks from one file. gesta's
changeset is the file as it was on disk, so splitting one file's changes into two commits means editing
the file twice and creating a changeset each time.

**A pending changeset is a claim about a disk that can drift.** It says "this is what the disk held",
and the disk moves on. `gesta brief` reports the difference:

```
branch:   main
head:     (empty branch)
next:     commit-work
changed:  3 file(s) differ from the head
pending:  cs25f2608a0b70, csc5029431fc07
```

A changeset created before the most recent edit does not describe the file any more. `status` and
`brief` show `stale_pending` for exactly that case, and `commit` refuses it:

```
$ gesta changeset commit cscd4f8cf21add
changeset cscd4f8cf21add no longer matches the working tree: a.txt
the snapshot holds the bytes from the moment it was made, so committing it now would record what
that file used to say
snapshot the tree as it is now: `gesta changeset create "<message>"`
to record the old bytes on purpose, put them back on disk first
```

The refusal costs one stat per file the changeset names, not a read: the worktree cache answers for
a file whose size and modification time have not moved. A file that did move is read and hashed
through its attribute plan, so a `text eol=lf` rule is not mistaken for an edit: the CRLF bytes on
disk and the LF bytes in the object have the same name. This is the one place where the model is
stricter than git on purpose. `git commit` writes the index and says "changes not staged"; a
changeset has no index, so a commit of a stale snapshot would have nothing to compare against and no
way to mention it afterwards.

One case is exempt, and it is the one that looks like a stale snapshot: `changeset create --hunk
PATH:N` records the committed bytes of that path with the named hunks replaced, while the checkout
keeps every hunk. A `staged_files` row names the file, and the refusal skips it, because the hunks
left out are meant to still be there. The rest of the file, the mode, and every other path go
through the same checks.

## What stays the same as git

Objects, trees, branches as pointers to a changeset, a head per branch, fast-forwards, three-way merge,
and the on-disk object format, which is why `git import`, `git export` and the smart HTTP transport all
work. The model differs in one place: what sits between the disk and history.

## The one-sentence version

git stages changes; gesta snapshots them, a whole file or the hunks you name.
