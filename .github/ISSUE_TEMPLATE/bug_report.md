---
name: Bug report
about: Something does not do what the documentation says it does
title: ""
labels: bug
assignees: ""
---

## What you ran

```
gesta ...
```

Include the full command, the flags and the repository path. A report without the command cannot be
reproduced.

## What you expected

One sentence. If the documentation says it, quote the line and link the file.

## What happened

The output, with the exit code. If it is a crash, the message from the terminal:

```bash
RUST_BACKTRACE=1 gesta ... 2>&1 | head -40
```

Redact anything that looks like a credential.

## Version

```
gesta --version
```

And the operating system, since the mount and the filesystem code differ by platform.

## Does it happen on a fresh repository

```bash
mkdir /tmp/repro && cd /tmp/repro
gesta init && gesta changeset create first --commit
```

If the answer is "only in my repository", say that: it makes the report a data problem rather than a
code problem, which is a different investigation.
