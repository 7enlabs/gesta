# Backup to a bucket

`backup-remote` snapshots the store, seals it with a passphrase and puts it in an S3 bucket.
`docs/backup.md` covers the local file. This page is what happened when the remote one was run against a
real bucket - not a fake endpoint in a test - and what it leaves behind.

```
GESTA_BACKUP_URL              s3://<bucket>/<prefix>
GESTA_S3_ENDPOINT             https://s3.ap-southeast-2.idrivee2.com
GESTA_S3_REGION               ap-southeast-2
GESTA_S3_ACCESS_KEY           the key
GESTA_S3_SECRET_KEY           the secret
GESTA_BACKUP_PASSPHRASE       what the backup is sealed with
```

The URL carries no credentials, and neither does the command line.

## What was measured

A store of 61 changesets and 2.2 MB, on IDrive e2 in `ap-southeast-2`:

```
push   6.6 s   sealed 61 change(s), 61 object(s)
               2,322,534 bytes sealed from 2,322,432 - sealing costs about 100 bytes
list   0.28 s  1 backup(s) under backups
pull   1.7 s   restored 61 change(s), 61 object(s), 1 branch(es), 0 tag(s)
prune  0.48 s  removed 1 backup(s); the newest 1 are kept
```

The restore was checked by content, not by exit code: `sha256sum` of a 2 MB binary in the source store and
in the restored store are the same string, and `gesta fsck` reports `repository is consistent (61
object(s), 0 orphan(s))`.

## A second implementation, self-hosted

The numbers above came from a hosted bucket. The same commands were run again against Garage 2.6.0 on
loopback: a different S3 implementation, which checks the SigV4 signature itself and serves path-style
requests over plain HTTP, so the client is not measured only against one vendor:

```
GESTA_S3_ENDPOINT              http://127.0.0.1:3900
GESTA_S3_REGION                garage
GESTA_BACKUP_URL               s3://backups/gesta-test
```

```
push   0.05 s   sealed 1 change(s), 2 object(s)
               1,132,646 bytes sealed from 1,132,544 (102 bytes of overhead)
list   0.02 s   1 backup(s) under gesta-test
pull   0.03 s   restored 1 change(s), 2 object(s), 1 branch(es), 0 tag(s)
push --keep 2   the newest 2 are kept; older ones are deleted
push --keep 1   1 backup(s) under gesta-test, after three pushes
```

The restore was checked by content, not by exit code: `sha256sum` of `a.txt` and of a 1 MiB random
`big.bin` match the source store byte for byte (`5891b5b5...` and `63be8866...`), and `gesta fsck`
reports `repository is consistent (2 object(s), 0 orphan(s))`. Three pushes kept 3, then 2, then 1
object, so retention deletes by name on this implementation too.

What these numbers do not show: transfer time. 1.13 MB against a bucket on the same machine in 0.05 s
says the seal and the request are cheap, not that a 2 MB backup crosses a continent in 6 s; the hosted
numbers above are the ones to quote for a transfer budget. The run used a debug build, which is slower
than the release one.

## Restoring needs a store to land in

`pull` replaces a repository's store, so it asks for a repository:

```
$ gesta backup-remote pull latest --yes
gesta: not a repository: /tmp/restored and no directory above it holds one (run `gesta init` here)
$ gesta init && gesta backup-remote pull latest --yes
restored 61 change(s), 61 object(s), 1 branch(es), 0 tag(s)
```

That is a papercut on the one day it matters - a machine that just died - and the message does say what
to run. It is not a bug to fix by guessing: a command that creates a repository wherever it is run is a
worse default than one that asks.

The restored store holds the objects, not the working tree. `gesta status` after a restore shows the
branch and the pending set; check the files out before believing a file is there.

## Retention

`push` keeps the newest `--keep` (default 7) and deletes the rest, so the bucket does not grow without a
decision:

```
$ gesta backup-remote push --keep 3
sealed 61 change(s), 61 object(s) into backups/gesta-....bak
the newest 3 are kept; older ones are deleted
```

`prune --keep N` does the same without uploading anything, for the day the policy changes:

```
$ gesta backup-remote prune --keep 1
removed 1 backup(s); the newest 1 are kept
```

Three rules worth writing down, each one measured or refused rather than assumed:

- **A backup is not a restore test.** The seal is authenticated, so `pull` refuses a backup whose bytes
  changed; but only a restore proves the objects inside are the ones that were there.
- **`prune` deletes by name order, and the names carry a UTC timestamp**, so "newest" is the sort the
  bucket already gives. A clock that jumps backwards can therefore keep an older backup and delete a
  newer one; the names are the record, and they are the only one.
- **The local store is not pruned by this.** Deleting a backup in the bucket frees bucket space and
  nothing else; what `gc` reclaims in a store is a separate command with its own measurement.

## What is not covered

A restore into a directory that already holds a *different* repository replaces its store. There is no
merge and no dry run: `--yes` skips the question, and the question is the only guard. Keep the backup's
key before pruning the copy you are replacing.
