# Large files: the storage half and the protocol half

A large file costs its full size in every version that changes it, and it makes every operation that
touches its row pay for it. Two separate mechanisms deal with that, and they are useful independently.

## The storage half

An object at or above 4 MB is written to `.gesta/objects/<first two hex>/<rest>` and its row keeps
only the hash and the size. A `.gitattributes` rule decides in both directions:

```gitattributes
*.psd  large      # always beside the database, whatever its size
*.json -large     # never, even when it is 20 MB
```

The reason a rule exists beside the threshold: the writer usually knows what a file is, and a
generated 20 MB JSON belongs outside the database for the same reason a binary does - a `VACUUM`, a
backup and a single-row read all copy an inline blob in full.

This half is invisible. The hash is still the object's name, and every reader asks `get_object_bytes`,
which checks the sidecar first. Nothing above the store knows which shape an object has.

## The protocol half

`gesta serve` answers two routes that make a tree of pointers resolvable:

| Route | Method | Answers |
|---|---|---|
| `/<repo>/info/lfs/objects/batch` | POST | which of the requested oids the store holds, and where to fetch each |
| `/<repo>/info/lfs/objects/<oid>` | GET | the object's bytes |

The request and response follow the published batch shape:

```json
{"operation":"download","transfers":["basic"],"objects":[{"oid":"<hex>","size":123}]}

{"transfer":"basic","objects":[{"oid":"<hex>","size":123,"authenticated":true,
  "actions":{"download":{"href":"http://host:port/<repo>/info/lfs/objects/<hex>",
                         "expires_at":"2099-01-01T00:00:00Z"}}}]}
```

Three decisions are worth recording because each one is a way the same feature goes wrong:

- **The `href` is absolute, built from the request's Host header.** git-lfs 3.4.1 rejects a
  path-only href with `missing protocol`; a real clone/pull failed until the href named
  `http://<host>/<prefix>/info/lfs/objects/<oid>`. A request with no Host keeps the path-only
  shape for unit tests. The scheme follows the transport: plain HTTP uses `http`, and TLS uses
  `https`, so a TLS client keeps its download on the encrypted connection.
- **A missing object is answered inside a `200`, not as an HTTP error.** One object the store does not
  hold must not fail the other ninety-nine in the same batch. The client reads `error.code` per object.
- **The batch response's `transfer` must be one the request offered.** The server answers with
  `"transfer":"basic"` only after checking the request's `transfers` list: omitting the list means
  `basic` per the spec, a list that includes `basic` is served, and a list without it gets a `422`
  naming the only adapter this server serves. A JSON `null` for `transfers` is treated like an
  omitted field, and an empty list gets the same `422` because it offers no adapter at all.
  Returning `basic` to a client that offered only
  another adapter violates the spec's MUST and leaves the client with a transfer it did not ask for.
- **An `upload` for an object the store already holds gets no actions block at all.** That answer is
  distinct from `Missing`: a client reading `Missing` for an upload retries forever, while an empty
  entry tells it the transfer is already done.

## What the tree holds

A pointer is exactly three lines, and the version line has to be first:

```text
version https://git-lfs.github.com/spec/v1
oid sha256:<64 hex>
size <decimal bytes>
```

`gesta git export` writes this instead of the object's bytes when the store kept the object in the
sidecar, so a `git clone` of the exported repository carries 130 bytes where the payload was.
`gesta git import` reads it back: the pointer names its oid, the object is resolved against the
sidecar, and the real bytes are written under their own hash. A round trip through git therefore keeps
a binary intact rather than replacing it with the pointer text.

When the object is absent on import the pointer is stored as the text it is. That keeps the round trip
lossless and leaves the missing object visible; inventing bytes for it would be worse.

## What is not here

- **No `lfs` subcommand.** A client that speaks git-lfs uses the two routes above. There is no
  command that stages a file as a pointer on the client side, because the export does that.
- **Locking exists, with limits.** `GET /locks`, `POST /locks`, `POST /locks/verify` and
  `POST /locks/unlock` are implemented, and `bench/lfs_locks.py` checks twelve properties of them
  against a live server. What a lock is here: a row in `lfs_locks`, one per path, holding an owner, an
  optional ref and a timestamp. A lock older than seven days is reclaimed when that path is next
  claimed, so a client that disappears does not block the path forever; a retry by the same owner
  inside the lease keeps the original lock. Releasing a path somebody else holds needs `force`, which is the
  server-side override git-lfs defines. A push whose bundle changes a path held by another owner is
  refused; streaming receive may already have decoded and stored unreferenced objects before the lock check,
  but it does not move the branch or install the changeset rows. `gc` can reclaim those objects. The lock
  does not yet declare `locking` attributes, so clients are not told which paths need a lock before editing,
  and Git smart-HTTP `receive-pack` is not covered by this bundle-path check.
  What is **not** here: the owner is whoever the request named
  in an `Authorization` header, so on a server with auth turned off every client is `anonymous` and a
  lock cannot tell two people apart.
- **`expires_at` is not enforced on read.** The value is emitted because a strict client rejects a
  response without it, and the object route does not check it afterwards. A leaked href works until
  the process stops, which is the same lifetime as a plain clone URL.
- **No `custom` adapter.** `serve --stdio` serves `git-lfs-transfer <path> upload|download`
  through `SSH_ORIGINAL_COMMAND` on the same pkt-line channel as the git services, and advertises
  protocol version 1 for the pure SSH adapter. Locking is not advertised. A client configured to use
  an external `custom` adapter command is not launched by this server.

## Measured

`bench/lfs.py`, ten checks, a gate step. It writes a 5 MB payload, exports the repository to a real
git repository, reads the blob back through `git cat-file` to prove it is three lines of text, then
starts a real server and drives the batch API over HTTP - including a missing oid beside the held one,
and a byte-for-byte comparison of what the download link serves against what was committed.

The pure SSH transfer protocol is covered by unit tests in `src/transport/lfs_ssh.rs`: version
negotiation, upload batch, `put-object`, `verify-object`, download batch, `get-object` and rejection
of a mismatched hash. This box has no `git-lfs` binary, so the real-client SSH round trip is not
exercised here; the HTTP path below was run with git-lfs 3.4.1.

```
10/10 lfs checks pass
```

Real client, run in this container with git-lfs 3.4.1:

```
git clone http://127.0.0.1:<port>/repo.git  # the path matters: git-lfs appends .git when absent
git lfs install --local && git lfs pull      # 3 MB object, bytes match
git lfs track "*.bin"; commit; git push      # upload batch, push succeeds
second clone + lfs pull                      # 4.5 MB object arrives byte for byte
```

The `/repo.git` suffix is client-side: a clone URL with no path makes git-lfs build
`host:port.git/info/lfs`, which is not a valid port. A repository mounted under a path is the
shape a real remote has, and the server already prefixes the batch route to it.
