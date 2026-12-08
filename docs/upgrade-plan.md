# Upgrade plan: what to fix and in what order

**Status: steps 1 to 3 of this plan are implemented in v0.3.0.** The measurements
below are the v0.2.0 baseline that motivated the work; the "Result" section at the
end records what changed and what is still missing.

**This page is history, and the prose in it describes v0.2.0.** Sentences here
like "there is no `undo`, `revert`, `restore`, `gc` or `fsck`" were true when
they were written and are false now - all six except `reset` exist, checked
against `gesta --help` on `main`. They are left in place because the plan is a
record of what was decided and why, and rewriting the record to match the outcome
would make it useless as a record. `docs/limits.md` is the page that describes
what gesta does and does not do today; read that one for the current state.

Every number here was measured, not estimated. The harness is `bench/bench.py`
(baseline) and `bench/replace_git.py` (20 end-to-end capability checks).

Measured 17/11/2026 in container `hermes-workspace`.

## 1. Current state

### Speed is not the bottleneck

| Measurement | Result |
|---|---|
| `changeset create`, 2,000 files | 47 ms |
| `changeset commit`, 2,000 files | 93 ms |
| `status`, scanning 2,000 files | 62 ms |
| `changeset create` when 1 of 2,000 files changed | 64 ms |
| `blame` on a 2,000-line file, history depth 1 | 22 ms |
| `blame` same file, history depth 20 | 14 ms |

Blame does not slow down as history grows: it reads the precomputed `blame` table instead of replaying every version. Speed is not worth optimising yet.

### Disk usage is the real problem

Same workload (a 500-line, 23 KB file, one line edited 30 times):

| System | Size |
|---|---|
| gesta | 911 KB |
| git | 102 KB |
| Ratio | **9.0x** |

Cause: every commit of a file writes the **whole file content** into `objects` as TEXT. git compresses and packs deltas. For an agent that edits large files thousands of times a day this cost is not ignorable.

Measured in isolation: 30 edits of one line in a 23 KB file grew the database by 732 KB, about 24 KB per single-line edit, which is exactly the file size.

## 2. Nine defects, ordered by damage

### P0: data loss, must be fixed before anything else

**Defect 1: merge neither updates the working copy nor detects conflicts**

Reproduction: branch `dev` changes `shared.txt` to "DEV VERSION", branch `main` changes the same file to "MAIN VERSION". Running `branch merge dev --target main` prints:

```
merged dev into main: 1 changeset(s) applied
```

It reports success. But:
- The file on disk still holds "MAIN VERSION", not "DEV VERSION".
- The `main` head already points at the dev changeset.
- `status` afterwards prints `M shared.txt` because the working tree no longer matches the head it just moved to.

The head and the working copy diverge with no warning. An agent that trusts the head and commits again will overwrite or drop the "DEV VERSION" content from history. This is silent data loss, the most dangerous class of bug in a source control system.

Two faults in one place:
- `merge_branch` only rewrites `parent` and `head`; it never writes files to disk.
- There is no conflict check. Two branches editing the same file still "fast-forward" cleanly.

**Defect 2: blame attributes by line content, so duplicates get the wrong author**

Reproduction: agentA writes a file containing two `return None` lines. agentB appends a third identical line. Blame output:

```
cs77dfe4bb52d7 agentA      1 | return None
cs77dfe4bb52d7 agentA      2 | other
cs77dfe4bb52d7 agentA      3 | return None
cs77dfe4bb52d7 agentA      4 | return None   <- agentB wrote this line
```

Line 4 belongs to agentB but is credited to agentA. Real code is full of `return None`, `}`, `import os` and blank lines, so the misattribution rate is high, not rare.

Cause: `recompute_blame` matches on **content** through a `HashSet`, with no notion of position or line identity. That is the direct consequence of choosing the cheap matching strategy.

### P1: wrong results, no data loss

**Defect 3: no way to undo**

`gesta --help` lists init, status, log, changeset, blame, history, checkout, branch. There is no `undo`, `revert`, `restore`, `reset`, `gc`, or `fsck`.

An agent editing files thousands of times a day with no undo means one bad write has to be repaired by hand or by rebuilding the repository. The fix is an **operation log**: every mutating command records a snapshot of repository pointers, so undo is a matter of reading the previous row and restoring the pointers. The objects never change, since they are addressed by content. gesta has no such layer.

**Defect 4: no `fsck`, so a broken repository goes unnoticed**

Nothing verifies integrity: an object missing for a `changeset_files` row, a `parent` pointing at a changeset that does not exist, a `committed` changeset with no `file_versions`. Those states were produced by the transaction bugs that have since been fixed, so existing repositories may already be corrupt with no way to detect it.

**Defect 5: no three-way merge, merge is fast-forward only**

No merge base is computed. When two branches diverge and touch the same file there is no concept of conflict, only "apply the changeset". The user is never asked, never shown a three-way diff, and has no way to resolve anything.

### P2: operational cost

**Defect 6: objects are never reclaimed**

A changeset created and never committed still leaves its object in `objects`. Measured: 5 pending changesets that were never committed left 5 objects occupying space permanently. There is no `gc`. An agent taking snapshots and discarding them accumulates garbage without limit.

**Defect 7: stores whole content, uncompressed, no deltas**

See section 1. This is the cause of the 9.0x ratio against git.

**Defect 8: no programmatic interface**

CLI only. No HTTP API, no MCP server. **Every query the interface offers is also exposed programmatically**, so a caller never has to read stdout.

**Defect 9: exact path matching, no rename detection**

Renaming a file is recorded as delete-plus-add, losing the file's entire history. git handles this with similar-object detection during diff.

## 3. Four upgrade directions, weighed by cost and payoff

### A: fix the P0 defects first (mandatory)

Scope: merge writes files to disk, detect conflicts, blame by position.

Correct blame needs line matching by sequence, not by set. The cheap approach that is good enough: walk versions oldest to newest, run an LCS (longest common subsequence) between consecutive versions, keep the old owner for lines inside the LCS and assign the current changeset to new lines. Cost is O(n·m) per version pair; for a few thousand lines that is a few million comparisons, acceptable.

Conflicts: compute the merge base with a bidirectional BFS over `parent`, then compare three versions (base, ours, theirs). If both sides changed the same region, report a conflict and stop without writing.

Estimate: 400 to 600 lines of Rust, 8 to 10 new tests. This has to land before gesta is used on any real repository.

### B: cut disk usage with compression (best payoff per line of code)

Instead of storing full content, store an operation list against the previous version:

- Keep `objects` for full objects.
- Add `deltas(hash, base_hash, ops)` holding (position, delete, insert) tuples.
- When reading an object not present in `objects`, walk the delta chain back to a base object and reconstruct.
- Periodically fold long delta chains into full objects (like a git pack).

Or the far simpler option: **compress each object with zstd or flate2**. Text compresses 3 to 5x. One `flate2::write::ZlibEncoder` on write, `ZlibDecoder` on read, and change `content TEXT` to `content BLOB`. Estimate: 3 to 4x reduction for about 40 lines of code, with no change to schema logic.

Recommendation: compress first (40 lines, 3 to 4x), then add deltas only if that is still not enough.

### C: operation log for undo

Add `operations(id, parent_op, kind, target_id, created_at, snapshot_json)`. Every mutating command also writes one operation row; `snapshot_json` holds pointer state (each branch head, current_branch).

With that, `undo` is just: load the previous operation and restore the pointers. Objects are untouched because they are immutable. The pointer is a row, not a copy, so undo costs nothing extra.

Estimate: 250 lines, 5 tests. High value because agents write wrong things constantly.

### D: MCP server

Wrap the existing commands as MCP tools: `gesta_status`, `gesta_changeset_create`, `gesta_blame`, `gesta_history`, `gesta_diff`, `gesta_log`. Use the `rmcp` crate or speak JSON-RPC over stdio directly.

Payoff: agents call directly without shelling out, without parsing text, with a clear parameter schema. This is the meaningful difference from git: a git MCP server wraps a heavy system, whereas gesta wraps SQLite directly.

Estimate: 300 lines. Do it after P0, because wrapping a system that still loses data only spreads the loss faster.

## 4. Recommended order

| Step | Work | Why | Estimate |
|---|---|---|---|
| 1 | Safe merge: write files, detect conflicts, compute merge base | Currently loses data silently | 400 to 600 lines |
| 2 | Sequence-based blame (LCS) instead of content-set matching | Currently misattributes authors | 150 to 200 lines |
| 3 | Compress objects with flate2 | 9.0x down to roughly 2 to 3x vs git | 40 lines |
| 4 | `fsck` integrity check | Detect repositories broken by older versions | 120 lines |
| 5 | Operation log and `undo` | Agents need to reverse wrong writes | 250 lines |
| 6 | `gc` to reclaim orphan objects | Garbage grows without limit | 80 lines |
| 7 | MCP server | Agent integration | 300 lines |

Steps 1 to 3 are the condition for calling gesta usable at all. Steps 4 to 7 are what make it good.

## 5. Not yet verified

These are inferences, with no measurement or source behind them:

- Behaviour at 100,000 changesets. Measured only up to 3 changesets and 2,000 files.
- The exact flate2 ratio on real Rust source. Inferred from typical text compression rates.
- Whether LCS stays fast enough for a 50,000-line file. Measured only up to 2,000 lines.
- Whether `rusqlite` with a BLOB column has memory problems for objects of tens of megabytes.
- WAL behaviour with many agents writing concurrently. Tried 8 processes, not 100.

## 6. Sources

Measurements come from runs on this machine, recorded in `bench/`. Design
decisions name the failure they prevent rather than the project that inspired
them.

## 7. Result after v0.3.0

### Implemented

| Defect | Fix | Evidence |
|---|---|---|
| Merge lost data silently | Real three-way merge: computes the merge base, applies both sides, writes merged content to disk, records a merge changeset with two parents, and refuses to move the head when a file conflicts (their version saved as `<file>.theirs`) | `merge3` unit tests + 2 e2e checks |
| Blame misattributed duplicate lines | Blame now matches line sequences (longest common subsequence) instead of a content set, so an appended duplicate belongs to its author | `blame_does_not_credit_a_duplicate_line_to_an_earlier_author` |
| No undo | Operation log records a pointer snapshot after every ref change; `undo` restores the previous snapshot and deletes that operation so a second undo walks further back | `record_and_undo_restores_the_previous_head`, e2e check |
| No `fsck` | Checks missing objects, dangling parents, branch heads pointing nowhere, and reports orphan objects; `--prune` deletes them | e2e check with a deliberately corrupted hash |
| No `.gitignore` | Gitignore-style matcher: `*`, `**`, `?`, anchored `/`, directory-only `/`, negation `!`, plus `.zenignore` and a database-backed list | 10 glob unit tests |
| Disk usage 9.0x git | zlib compression per object, applied only when it actually shrinks the row (small files stay raw), and the redundant `working_copy` table was deleted because nothing read it | 3.26x on the same workload |
| No remote | `clone`/`push`/`pull` over a zlib bundle written through the real serialise/parse path, with per-object hash verification on receipt | 4 unit tests + 2 e2e checks |
| No `diff` / `show` / `restore` / `tag` | All implemented | e2e checks |
| Deletions not tracked | `changeset create` records deletions; `status` reports them | e2e check |

### Measured after the work

| Metric | v0.2.0 | v0.3.0 |
|---|---|---|
| End-to-end capability checks | 6 of 20 | **20 of 20** |
| Unit tests | 24 | **57** |
| Disk vs git, 21 versions of a 42 KB file | 8.9x | **3.26x** |
| Disk vs git, 1000 small files | 6.08x | **6.08x** (unchanged) |
| `changeset create` 2000 files | 47 ms | 54 ms |
| `commit` 2000 files | 93 ms | 95 ms |
| `status` 2000 files | 62 ms | 45 ms |
| aislop | 94/100 | **100/100** |
| Largest source file | 1,278 lines | **946 lines** |

### Still missing, and why it matters

1. ~~**No network transport.**~~ **Done in v0.3.1.** `gesta serve` exposes a
   repository over HTTP and `clone`/`push`/`pull` speak it. Eleven checks in
   `bench/http_remote.py` drive a real socket, including a refused rewind, a
   merge across two clones, and a second clone seeing the pushed history.
   Access control landed in v0.4.0: read and write tokens, hashed storage
   option, refusal to serve a public address without tokens. Still missing: TLS.
2. **Small-file overhead.** 6.08x git for a tree of 1000 tiny files. The cause is
   per-row SQLite and index overhead, not content. Fixing it needs packing
   several small objects into one row, which is a schema change.
3. **No rebase, cherry-pick, bisect, hooks, submodules, LFS, `.gitattributes`.**
4. **Conflicts are not interactively resolved.** You edit the files and commit.
5. **Blame is sequence-based.** A line moved and edited in the same commit loses
   its original author.
6. **Performance was measured to 5,000 files and 200 changesets when this page
   was written.** It has since been measured at 97,293 files - a shallow clone of
   the Linux kernel - with every number in `docs/limits.md`, and the quadratic
   path in `status` and `changeset create` that was found and fixed at 5,000
   files was found again at 97,000: `fsck` ran 3,085 s against a store whose
   correctness was never in doubt, because its orphan query asked in hash terms
   and could not use the indexes that exist. It now runs in 0.9 s.

### Judgement

gesta can serve as the source control for a single developer or a set of
agents on one machine or on a trusted network. Every daily operation exists,
merges are safe, and nothing is lost silently. A second machine can clone, push
and pull over HTTP.

**Two claims that stood in this section are no longer true, and both were about
security, which is the worst kind of stale.** They are corrected here rather than
deleted, because a reader who saw the old text deserves to know it changed:

- *"There is no TLS"* - wrong. `gesta serve --tls self-signed` generates a
  certificate and prints a pin for clients; `--tls <cert.pem> --key <key.pem>`
  takes an existing pair. `gesta remote clone --pin <fingerprint>` is what a
  client uses against a self-signed one.
- *"no authentication, so anyone who can reach the port can push"* - wrong, and
  wrong in the dangerous direction: it reads as "you must not expose this",
  which stopped being the whole story once tokens landed. Measured on this
  commit: a store with no token file answers `access: open, loopback only` and
  the endpoint returns **200** without credentials; after
  `gesta remote token add read reader` the same request without a header
  returns **401** and with the token **200**. Roles, branch scope and path scope
  are per token, `remote token list` shows only the last four characters, and
  `remote token audit` says what the server allowed or refused and why.
  `docs/credentials.md` is the reference.

What is still true: exposure is a decision the operator makes. A server with no
`.gesta/auth` is open to whoever can reach the bind address, so the default
`--bind 127.0.0.1` is doing real work and should not be changed casually.

Small-file heavy trees still cost **6.08x git in disk** on the v0.2.0 baseline
this page measured. `docs/storage.md` records where that stands now, and it
remains a real blocker for shared use.

Calling it a git replacement today would be wrong. Calling it usable for agent
work on a trusted network is accurate, and that claim now rests on 1,084 unit
tests and a 425-step gate, not the 67 unit tests and 20 end-to-end checks the
first version of this paragraph cited.


## 8. v0.3.1: HTTP remote

### What was built

`src/http.rs` is a hand-written HTTP/1.1 server and client on `std::net`. No TLS
stack, no async runtime, no new dependency: the protocol surface is small enough
to test directly.

| Endpoint | Purpose |
|---|---|
| `GET /v1/health` | liveness, answers `ok` without touching a repository |
| `GET /v1/branches` | `name<TAB>head` per line |
| `GET /v1/bundle?branch=X&have=a,b` | zlib bundle of what the caller lacks |
| `POST /v1/bundle?branch=X` | receive a bundle; 409 on a rewind |

### Bugs the network exposed

Each of these worked locally and broke as soon as two repositories talked:

1. **Push did not update the working tree.** The served repository had the
   changeset in its database but not the file on disk, so `status` inside the
   origin directory reported the pushed file as deleted. Fixed by materialising
   the tree after both sending and receiving.
2. **`restore_worktree` only read the head changeset.** A file added by an
   earlier changeset was never written, so a clone of a two-commit repository
   produced one file instead of two. Fixed with `tree_at`, which takes the newest
   version of every path reachable from the head.
3. **The server checked ancestry before applying the bundle.** The incoming head
   does not exist in the receiving database until the bundle is applied, so every
   legitimate push was rejected with "pull first". Fixed by applying first,
   verifying after, and rolling the branch ref back on rejection.
4. **Pull overwrote the local branch head.** `apply_bundle` moved the branch to
   the fetched head, discarding local changesets that had not been pushed, and
   then the merge compared a branch against itself and did nothing. Fixed by
   separating data ingestion from ref movement: pull applies objects without
   touching the branch, points a tracking branch (`origin/main`) at the fetched
   head, and merges that into the local branch.

### Verification

| Suite | Result |
|---|---|
| `bench/http_remote.py` | 11/11 over a real socket |
| `bench/replace_git.py` | 20/20 |
| Unit tests | 67 |
| clippy | 0 warnings |
| aislop | 100/100 |

A three-machine scenario (server, clone B, clone C, then D cloning late) was run
by hand: all four ended with the same file content, clean working trees, and the
full changeset history including the merge commit.


## 9. v0.4.0: access control

### What was built

`src/auth.rs` holds a token store and two roles. `remote token add <role> <name>`
generates 32 random bytes from the OS entropy source and writes the entry to
`.gesta/auth`. Without a token file the server refuses to bind anywhere except
loopback, so an open port is never the accidental default.

### The design choice that mattered

Storing tokens in clear in the auth file is convenient and wrong: whoever reads
the file gets working credentials. The first version did exactly that, and a test
proved it by presenting the file's contents and getting a 200.

The file now accepts a second form, `sha256:<digest>:<role>:<name>`, written by
`--hashed`. Verifying it is the same comparison the clear form already needed,
since entries are hashed at load either way. The difference is that a leaked file
contains no usable credential: presenting the digest itself is rejected, and only
the preimage authenticates. Two tests pin this, one on the happy path and one that
the digest cannot be used as a token.

### Verification

| Check | Result |
|---|---|
| `bench/http_auth.py` over a real socket | 18/18 |
| `bench/http_remote.py` | 11/11 |
| `bench/replace_git.py` | 20/20 |
| Unit tests | 82 |
| clippy, aislop | clean |

The auth suite covers anonymous refusal, a wrong token, a read token cloning but
not pushing, a write token pushing and the file landing on disk, a public bind
without tokens being refused, and a loopback bind without tokens still working.

### Still missing

TLS. Credentials travel in clear over plain HTTP, so the proxy is not optional
beyond a trusted network. Beyond that: no per-branch permissions, no token
expiry, no revocation command, and no audit log of who pushed what.

## 10. v0.4.1: agent interface, stat cache, concurrent writes

The original review named five gaps. Three are now closed, one is half closed.

### Closed

| Gap | What was built |
|---|---|
| stdout as the only interface | `--json` on every read command, plus `gesta mcp` speaking JSON-RPC |
| no way to write without a working copy | `POST /v1/changeset`, blobs written straight into the store |
| I/O cost grows with tree size | `worktree_cache`, keyed on `(mtime, size)` |
| write contention under parallel agents | `with_retry` around every mutating command |

### Why the stat cache is shaped that way

The first version had the right columns and the wrong loop: it deleted the whole cache on every scan, so it never served a hit. The second version cached, but still hashed every file, which is the cost the cache exists to avoid. The scan now compares `(mtime, size)` before reading a file, and re-hashes anything it does read, so a stale row cannot hide a change. On 8,000 files with one file edited, 7,999 paths come from the cache and one is re-read.

The residue is honest: a file rewritten within the same second at the same size looks unchanged to the stat check. git has the same weakness in its index, and a changeset creation re-hashes everything it records, so the window only affects what `status` reports, never what a commit contains.

### Why concurrent commits failed

`busy_timeout` was set to 10 s and looked sufficient. It is not, for this case. A reader waiting on a writer is queued by the timeout, but two writes starting at once return `SQLITE_BUSY` immediately once a transaction has begun reading. Twenty parallel `changeset commit` calls produced one success and nineteen `database is locked`.

The fix is not a longer timeout. `store::with_retry` catches only `DatabaseBusy` and `DatabaseLocked`, pauses 5 ms, doubles the pause up to 250 ms, and gives up after 60 s. Anything else propagates at once, so a real SQL error is never retried into a loop. Twenty parallel commits now all succeed, and `fsck` reports a consistent repository afterwards.

### The defect that came out of the remote changeset work

`hash_at_point` read `file_versions`. A deletion writes a row in `changeset_files` with no hash and no row in `file_versions` at all, so the lookup walked past the deletion and returned the last version before it. A deleted file came back. `tree_at` already read `changeset_files` for exactly this reason; `hash_at_point` now does too, and a regression test pins it.

The second defect was the same shape. `changeset_from_content` compared new content against `committed_tree`, the head tree, so a file written into a pending changeset was invisible to the next call. Deleting it answered "nothing to delete". `effective_tree` projects the pending changesets onto the head in creation order, and that projection is now the base for both edits and deletes.

### Verification

| Check | Result |
|---|---|
| `cargo test --release` | 129 |
| `bench/replace_git.py` | 20/20 |
| `bench/http_remote.py` | 11/11 |
| `bench/http_auth.py` | 18/18 |
| `bench/mcp_json.py` | 14/14 |
| `bench/api_changeset.py` | 13/13 |
| `bench/concurrency.py` | 8/8 |
| clippy | 0 warnings |
| aislop | 88/100, 3 warnings, all `.unwrap()` inside a `#[cfg(test)]` fixture |

### The third defect, found by the concurrency suite

`show main:f19.txt` answered "f19.txt does not exist at main" for a file that was
in the head tree, on a repository where the database plainly listed all twenty
paths. The revision argument was passed into a function that only walks changeset
ids, and a branch name is not one. `resolve_rev` now accepts a branch, a tag or a
changeset, and the CLI, the HTTP file endpoint and the MCP read tool all use it.

The lesson generalises: every caller that takes a revision was written against
whichever kind the author had in mind that day. One resolver, used everywhere,
removes the class.

### Still missing

TLS. Delta compression, so a 500 KB file edited fifty times still stores fifty compressed copies. Sparse checkout, so a monorepo can expose one directory. Conflict output as structured JSON with line numbers, so an agent can resolve without parsing markers. Token expiry and revocation.

## 11. v0.5.0: TLS, deltas, sparse checkout, structured conflicts

Four gaps were left after v0.4.1. All four are closed.

| Gap | What was built | Where |
|---|---|---|
| no TLS | `serve --tls <cert\|self-signed>`, client `--pin`, rustls with ring | `src/tls.rs` |
| conflict output was markers only | `branch conflicts`, `merge --json`, MCP tool, both sides with line numbers | `src/conflict.rs` |
| no sparse checkout | `sparse set/list/clear`, scope applied to both sides of the scan | `src/sparse.rs` |
| every version stored whole | line delta against the previous version, verified on write and read | `src/delta.rs` |

### The TLS decision that matters

A client verifies against the public roots by default. A self-signed certificate
is accepted only when its fingerprint is given with `--pin`. Writing a verifier
that returns `assertion()` for any certificate would have been three lines and
would have made the TLS decorative, which is worse than plaintext because it
looks safe.

Pinning does skip the chain check. It does not skip the handshake signature, and
a different certificate fails with both fingerprints printed, so an operator can
see what changed. The bench suite checks the three refusals: no pin against a
self-signed certificate, a wrong pin, and `serve --tls` without tokens.

One bug only a real socket exposed: the server dropped the TLS stream without
sending close_notify, so the client read a complete response and then reported a
truncated one. The server now closes the session explicitly, and the client
tolerates a missing close_notify when the response is already whole.

### Why the delta is small and safe

Delta encoding is where a storage layer invents silent corruption, so the format
is verified at both ends: `encode` rebuilds the target and returns nothing if the
rebuild differs, and `get_object` checks the rebuilt bytes against the SHA-256
that names them. A delta is stored only when it beats the compressed whole
object, measured per object.

Measured on 558 KB edited one line fifty times: 1,504 KB to 692 KB, against
git's 886 KB. Before this, `stats` reported a 1716x compression ratio by
counting only the object table and ignoring delta payloads, which was true and
misleading; the line now includes both and a real history shows 1431x.

### Why sparse checkout needed both sides

Materialising fewer files is the easy half. The hard half is the scan: a tracked
file that was never checked out is indistinguishable from a deleted one, so a
naive `status` reports the rest of the repository as deleted and the next commit
removes it. The scope is applied to the disk side and to the committed side, and
two checks exist only for that case, including a pattern that matches nothing.

### Verification

| Check | Result |
|---|---|
| `cargo test --release` | 173 |
| `bench/replace_git.py` | 20/20 |
| `bench/http_remote.py` | 13/13 |
| `bench/http_auth.py` | 18/18 |
| `bench/mcp_json.py` | 14/14 |
| `bench/api_changeset.py` | 13/13 |
| `bench/concurrency.py` | 8/8 |
| `bench/conflicts.py` | 13/13 |
| `bench/sparse.py` | 16/16 |
| `bench/tls.py` | 12/12 |
| `bench/delta_vs_git.py` | 3/3 |
| clippy | 0 warnings |

### What is still missing

Many tiny files still cost 6.08x git, because per-row overhead dominates when an
object is a few dozen bytes; the fix is packing several small blobs per row.
There is no rebase, cherry-pick, bisect, hooks, submodules, LFS or
`.gitattributes`. A token cannot be revoked before its expiry without editing the
auth file. Sparse checkout is pattern based, not a virtual filesystem, so a file
outside the scope is absent rather than fetched on demand.

## The three scale numbers, measured

This file listed three measurements as not yet taken. They are taken now, and two of the three came out
better than the list assumed.

### One hundred writers, one branch

```
100 processes, each creating and committing its own file, same branch
committed      98
refused         2   "nothing to snapshot: working tree matches branch main"
"database is locked"   0
wall            0.2 s
```

Zero lock errors, and the two refusals are correct rather than lost work: a commit snapshots the whole
tree, so when a peer commits first it takes the other writer's file with it, and the second writer is
told there is nothing left to snapshot instead of writing a second, redundant changeset. The old
number this file was written around - 20 parallel commits producing 19 `database is locked` - is gone.

### A fifty-thousand-line file

```
first commit   0.09 s
diff           0.06 s, 232 bytes of output for three changed lines
commit         0.11 s
```

The diff is the number that matters: a line-based algorithm that fell back to quadratic behaviour on a
large file would show up here as seconds, and the output is three hunks rather than the whole file.

### A hundred thousand changesets

Not run to completion. What is measured:

```
changesets in the store        8,798   (11.3 MB of store, 1.3 KB per changeset)
commit at that depth          17.1 ms  median, 20 commits
commit in a fresh repository  26.9 ms  median, 20 commits
```

Commit cost does not grow with history: a store with 8,798 changesets commits *faster* than an empty one,
because the database is warm and the tree is one file. At 17 ms the full 100,000 would take about
28 minutes, which is a measurement to schedule rather than a risk to guess at. The earlier estimate in
this file was that history size would be the problem; it is not.
