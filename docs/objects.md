# One object at a time

A clone is the unit git and gesta both start from, and it is the wrong unit for a reader. Measured on
this repository's own benchmark: 1 GB of binaries cost **2,097,451,008 bytes** on disk to clone
(`docs/speed.md`). A reader that wants one file pays for the repository.

An object is immutable and addressed by the hash of its bytes. That makes one of them safe to ask for
alone and safe to cache without ever revalidating.

```
GET /v1/object?id=<64 hex>          -> the object's bytes, application/octet-stream
gesta fetch-object <id> --remote http://host:8787 [--token t]
```

Measured by `bench/one_object.py` on a 4 MiB file:

```
one object      4,194,304 bytes over the wire
a clone         8,388,608 bytes (the 2x in docs/speed.md, same ratio)
second ask      0 bytes: answered from .gesta/cache/objects
```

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

The macOS driver does not use them yet, and that is worth saying precisely: `gesta mount` on macOS
serves the branch over NFSv3 on the loopback and lets the kernel mount that, because macFUSE is a
kernel extension a CI runner cannot approve. It reads through `store::treeindex` directly, which is
the same lookup an object-at-a-time fetch would populate. Making the mount fetch on demand - one
object per first read, cached at `.gesta/cache/objects` - is the next step, and the pieces for it are
the endpoint and the cache above.
