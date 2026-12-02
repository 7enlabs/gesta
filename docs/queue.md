# The land queue

`land` protects one landing from another: it reads the target head, merges, and writes only if the
target still has that head, so a second writer's lost update becomes a refusal instead of silent loss.
What it did not protect is a series. Five reviewed branches landed by hand race each other, and the
second one to run fails against a target the first one moved, so the order ends up being the order
someone typed commands.

```
gesta queue add feature-a          # records the head now
gesta queue add feature-b
gesta queue list                   # 1. feature-a -> main, 2. feature-b -> main
gesta queue land                   # lands from the front, in order
```

## It is a file, not a table

The queue lives at `.gesta/queue`, one line per entry:

```
branch <TAB> target <TAB> head at the time it was queued <TAB> unix seconds
```

Four reasons, in the order they mattered:

1. it is short, and a human reads it as often as the tool does;
2. it has to survive a crash mid-land, so it is replaced by writing a temporary file and renaming it
   over the real one - a half-written queue would either lose entries or land one twice;
3. it is one file per repository, so a copy of the repository carries it;
4. a table with a `status` column would need three states (`queued`, `landing`, `landed`) and a
   recovery rule for the second one. A file that is rewritten atomically needs neither.

## The head is the review guarantee

Each entry records the branch head at the moment it was queued. `queue land` refuses a branch whose
head moved after that:

```
feature-c moved since it was queued: expected 9f2c1a4b0d3e, found 4a7b9912c0de.
Nothing behind it lands until the queue is corrected (1 waiting).
```

That is the point of recording it: what lands has to be what was reviewed. A branch that gained a
commit after review is not "slightly out of date", it is unreviewed code heading for the target.

## Stopping, not skipping

A conflict stops the queue and leaves every entry in place, including the one that failed:

```
2 file(s) conflict when landing feature-d onto main: a.txt
the queue stopped at feature-d. 2 entries are still waiting; the target was not moved.
```

Skipping past a blocked entry is how a series stops making sense: entry three was reviewed against a
target that did not contain entry two. Fix the conflict, queue again, land again.

`bench/land_queue.py` checks all three properties as a gate step - order, review, stop - because a
queue that quietly lands something it should not is worse than no queue.
