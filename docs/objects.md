# One object at a time

A clone is the unit git and gesta both start from, and it is the wrong unit for a reader. Measured on
this repository's own benchmark: 1 GB of binaries cost **2,097,451,008 bytes** on disk to clone
(`docs/limits.md`). A reader that wants one file pays for the repository.

An object is immutable and addressed by the hash of its bytes. That makes one of them safe to ask for
alone and safe to cache without ever revalidating.

```
GET /v1/object?id=<64 hex>           -> one object's bytes, application/octet-stream
POST /v1/objects                      -> JSON {ids:[...]} -> bounded batch of base64 objects
GET /v1/tree?rev=<rev>&path=<prefix> -> JSON with files: [{path, hash, size}, ...] and count
gesta fetch-object <id> --remote http://host:8787 [--token t]
gesta fetch-tree <rev> --path <prefix> --dest <dir> --remote http://host:8787 [--token t]
```

`fetch-tree` checks out one subtree over the read API. It asks `/v1/tree` for the same `(path,
hash)` list `gesta ls --json` prints locally, then fetches only the hashes missing from
`.gesta/cache/objects` through `/v1/objects` in batches of up to 128 IDs. It stores no changesets
and no store database, so a
sparse CI checkout pays for its files rather than for the repository. A tree entry that is empty,
absolute, contains `..`, or names `.gesta`, `.zenforge`, or `.git` is refused before any byte is
written. `/v1/tree` itself refuses a path- or branch-scoped token because a whole-tree listing would
name paths outside its scope.

Measured by `bench/one_object.py` on a 4 MiB file:

```
one object      4,194,304 bytes over the wire
a clone         8,388,608 bytes (the same 2x a clone costs)
second ask      0 bytes: answered from .gesta/cache/objects
```

`bench/fetch_tree.py` checks out two files under `src/` with no history in the destination, then
checks the second run answers both blobs from the same cache.

## The cache is outside the store

`.gesta/cache/objects/<id>`. It holds a copy of what the remote already has, so losing it costs a
download and nothing else, and `gc` never has to reason about it. The file is written to `<id>.part`
and renamed into place, because a crash mid-write must not leave a short file that the next run would
serve as a cache hit.

## Every fetch is checked against the id that named it

A remote that answers the wrong bytes for a hash is either broken or hostile, and the client is the
only place that can tell. The fetch computes the hash of what arrived and refuses on a mismatch:

```
the remote sent 4194304 bytes whose hash is 9c1f..., not 4a7b...
```

## What this does not scope

The id names the bytes; there is no path to check a scope against. A token that knows a hash can
fetch that object even if the file lives outside its path scope. That is a property of content
addressing rather than an oversight, `docs/credentials.md` says so, and the answer to it is to keep
the hash space and the token scope aligned per repository rather than per file: a token that may read
`docs/**` on a repository whose binaries it must not have is a token for a different repository.

## Why this is the substrate for a lazy mount

A mount that materialises files on first read needs exactly two things: a way to ask for one object
by hash, and a cache that survives. Both are here and both are measured.

`gesta mount /mnt/x --remote http://host:8787 --branch main` uses them for real. The NFS driver
asks `/v1/tree` for the revision once, then fetches each file from `/v1/object` on its first read
and stores it under `.gesta/cache/objects` of the current repository (or current directory). A
later read of the same file is answered from that cache, and no object is fetched during the mount
or during a directory listing. `--token` is accepted for a server that requires one. The local
`fuse` driver still reads the local store directly; a remote mount always uses the NFS driver and
refuses `--via fuse`.
