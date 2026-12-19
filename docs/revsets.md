# Revsets

`log` prints the newest N. `history` prints every version of one file. `grep --history` finds text in
the history. None of them answers the question that comes next before a merge: **what does this branch
have that main does not**.

(`log --path <path>` is the narrower question - which changesets touched this path - and it does not
need a revset. `history` is one file's versions; `log --path` is the same subset of the log, with the
log's formatting and filters. Both read the covering `(path, changeset_id)` index.)

```
gesta log --revset "main..feature"                 the two commits feature adds
gesta log --revset "branch:agent/* and not author:bot"
gesta log --revset "(main..feature) and author:alice"
```

## Grammar

From loosest to tightest binding:

```
expr    := or
or      := and ('or' and)*
and     := unary ('and' unary)*
unary   := 'not' unary | range
range   := postfix ('..' postfix)?        a..b = what b has that a does not
postfix := primary ('^' | '~' N)*         parent, and Nth ancestor
primary := '(' expr ')' | branch:<glob> | author:<glob> | <word>
```

`<word>` is a branch head (`main`, `feature`), every branch head (`head`, `@`), or a changeset id
prefix, which is what a caller copies out of a log line.

## Three decisions that took a second pass

**`not` sits outside a range.** The first parser read `not main..feature` as `(not main)..feature`,
which answers an empty set because a range wants ancestors on its left. The question a reviewer types
means the complement of the range, and one unit test now holds that.

**`a..b` excludes the merge base.** `main..feature` is the ancestors of `feature` minus the ancestors
of `main`, so a commit both branches contain is in neither side. That is the same rule `jj` uses, and
it is what makes the answer "the work this branch adds" rather than "everything it can see".

**An empty result is an answer.** A range with nothing in it prints the same "no changesets" line as an
empty repository, exit code 0. A branch that adds nothing is not an error.

## Both output forms agree

`--revset` filters `--oneline` and `--json` the same way, through one helper: a set that printed
differently in two forms would be two features sharing a name. Both forms raise the SQL limit when a
revset is given, because a `--limit 20` applied before the filter would hide every match past the
twentieth row.

## What is not here

No dates (`date:>2026-12-01`), no `::` ancestor operator written as a range suffix (`x::`), no set
arithmetic beyond `not`. Those are the parts of a revset language that need an index per field rather
than a walk, and the walk is what answers in under a millisecond on the histories this tool stores.
`bench/revsets.py` holds the shapes that exist as a gate step.
