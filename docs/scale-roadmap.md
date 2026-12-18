# Scaling Gesta: what the other systems do, and what we should copy

Research notes behind the scale roadmap. Every claim is tagged:

- `[S]` read directly from primary docs/source of the named system.
- `[I]` our inference or proposal, not a claim made by that system.

No independent peer-reviewed benchmark exists for million-file monorepos. Every published
number below is a vendor claim. Gesta's own numbers are measured on our bench harness and
labelled as such.

Sources are listed per section. Pinned commits for the two open-source systems:
Sapling `a1790df113c89dacdb25ff150030e5d92b7eb3c6`, jj `fcc66730f63476d316c3251766cd1c1730e33e53`.

## The one structural lesson

`[I]` There is no single index that makes a repository fast. Git scales along four separate
paths, and each one answers a different question:

| Question | Mechanism |
|---|---|
| "what changed on disk?" | index + stat cache + untracked cache + fsmonitor |
| "what is the history of this path?" | commit-graph + generation number + changed-path Bloom |
| "what is in this commit?" | tree/blob store; partial clone makes this *slower* |
| "how do I get the objects?" | multi-pack-index + reachability bitmap + partial clone + sparse checkout |

Gesta should therefore own several derived indexes, each with one job, each rebuildable, each
with a fallback when absent. Choosing a storage format matters far less than keeping those four
questions on separate code paths.

## P0 - required before we accept a large monorepo

### 1. A commit index that is an array, not a table join `[S]`

Git's commit-graph stores commit OID, root tree OID, parent positions as 32-bit offsets into the
same file, generation number and commit date. Because a parent is an integer offset, walking the
DAG is a scan over an array instead of parsing an object per commit. The format caps at roughly
1.8 billion commits because the offset is 32-bit.

Gesta today walks `changesets` in SQLite and joins per commit. `[I]` We need a separate
commit-index: integer node id, parent as offset, sequential or mmap read, written incrementally
on commit. Design the id wider than 32 bits from the start, or page it.

Source: https://git-scm.com/docs/gitformat-commit-graph

### 2. Generation numbers, so impossible ancestors are cut before any diff `[S]`

The commit-graph stores either a 30-bit topological level (v1) or a 31-bit corrected commit date
offset (v2, the default). Either lets Git discard a commit that cannot be an ancestor without
touching its content. v1 degrades badly on merge-heavy history; v2 costs an extra chunk and an
overflow table.

`[I]` Store both topological level and corrected timestamp in our commit index, updated
incrementally. Use them for `log --graph`, `contains`, `merge-base`. Never recompute by walking
every changeset.

Source: https://git-scm.com/docs/git-commit-graph

### 3. A changed-path index, because `blame` and `log -- path` are our hot queries `[S]`

Git optionally writes a Bloom filter per commit over the paths changed against the *first*
parent. Murmur3, double hashing. A commit that changes nothing gets an all-zero filter; a commit
that changes more than 512 paths gets an all-one filter and the filter stops helping. Bloom
filters have false positives but no false negatives, so they never hide a commit, they only fail
to prune.

`[I]` Gesta's two heaviest read paths are `blame` and `log -- path`. We need a path-history index
keyed by changeset, not by branch head. Cap the changeset size above which we skip the filter,
build it in the background, and prune candidates before diffing.

Source: https://git-scm.com/docs/git-commit-graph

### 4. An object catalog plus reachability bitmap `[S]`

Git's multi-pack-index records where each object lives across many packs, so a lookup does not
open every `.idx`. `--bitmap` adds reachability bitmaps for the whole pack set; `--incremental`
appends a layer instead of rewriting; `--preferred-pack` resolves duplicates. Scalar disables
client-side bitmaps because they are a server optimisation.

`[I]` Gesta already has `pack::placement`, which is the same idea at a smaller scale. It should
become a real catalog with incremental layers and a reachability bitmap for clone/fetch and
`rev-list`. Compaction must run in the background, never as a full rewrite on the request path.

Sources: https://git-scm.com/docs/git-multi-pack-index,
https://git-scm.com/docs/gitformat-pack

### 5. Sparse index, not just sparse checkout `[S]`

Cone mode restricts sparse-checkout to directories, which keeps the pattern set small and avoids
the O(N*M) matching of a full pattern set. A sparse index replaces every out-of-cone file entry
with a single empty directory entry, shrinking the index and speeding up `status` and `add`. It
must be enabled explicitly (`--sparse-index`), and it is still marked experimental; tools that do
not understand sparse directory entries break.

`[I]` Gesta already scopes both sides of the comparison so an out-of-scope file is not reported
as deleted. That is the right failure mode. Next: keep only materialised paths in the index, keep
the hot path to directory prefixes, and push glob patterns to a cold path. Add tests for an empty
scope and a scope that matches nothing.

Source: https://git-scm.com/docs/git-sparse-checkout

### 6. Lazy object fetch must be batched, or it repeats Git's worst mistake `[S]`

`--filter=blob:none` keeps commits and trees and drops blobs; `--filter=tree:0` drops trees too.
Missing objects are fetched from a promisor remote on demand. Git's dynamic fetch issues one
fetch-pack per missing object, over protocol V0, re-reading `info/refs` each time, and can prompt
for credentials repeatedly.

`[I]` If we ship partial clone, the wire protocol must accept many OIDs per round trip and stream
many objects back. Cache negative lookups. Offer a prefetch mode. A per-object RPC would
reproduce exactly the pathology Git is criticised for.

Sources: https://git-scm.com/docs/partial-clone, https://git-scm.com/docs/git-clone

### 7. A "large repository" profile, shipped as one switch `[S]`

Scalar is a configuration layer, not a new object format. It clones blobless, sparse-checks-out
top-level directories only, puts the worktree under `src/`, and runs maintenance in the
background. Notable settings: `commitGraph.changedPaths=true`, `fetch.unpackLimit=1`,
`gc.auto=0`, `index.skipHash=true`, `index.threads=true`, `index.version=4`,
`status.aheadBehind=false`, `pack.useBitmaps=false`, `pack.usePathWalk=true`, and
`core.untrackedCache` on everywhere except Windows.

`[I]` Gesta should ship the same thing as one profile: background maintenance, nothing heavy in
the foreground, compressed index, persistent stat cache. Users should not have to assemble ten
settings by hand.

Source: https://git-scm.com/docs/scalar

### 8. A filesystem watcher is optional, never load-bearing `[S]`

`git fsmonitor--daemon` uses OS notifications and answers `status` over IPC. On Linux it uses
inotify, which defaults to about 8192 watches per user; large trees need
`fs.inotify.max_user_watches` raised. It refuses network mounts by default, does not understand
submodules, and its Unix-socket IPC does not work over NTFS/FAT32.

`[I]` Gesta has no daemon today, so `status` is a stat scan. At a million files that scan is the
bottleneck. A watcher should be an optional accelerator with a parallel fallback scan, never a
correctness dependency. Handle the inotify limit explicitly on Linux; use native APIs on Windows
and macOS.

Source: https://git-scm.com/docs/git-fsmonitor--daemon

### 9. An operation log as a first-class store, not a feature `[S]`

jj stores every ref and workspace change as an operation pointing at an immutable `view` object.
The op-log head is a filename in a directory, so a transaction is "write new file, delete old
file" and is atomic without locking. Concurrent heads are merged three-way, with conflicts
recorded in the view. `jj op log`, `jj undo` and `jj op restore` are all reads over this log.
jj has no garbage collection for its own data yet.

`[I]` Gesta already has `remote replicate --bidirectional` and reports `diverged`, which is the
same problem jj solves with view merging. An op log would give us undo and restore for free and
make replication a log append. We must ship GC and compaction with it, not after it.

Sources: https://github.com/jj-vcs/jj/blob/fcc66730f63476d316c3251766cd1c1730e33e53/docs/operation-log.md,
https://github.com/jj-vcs/jj/blob/fcc66730f63476d316c3251766cd1c1730e33e53/docs/technical/concurrency.md

### 10. Segmented graph, if we want clone cost proportional to merges `[S]`

Sapling splits the changelog into graph shape (`IdDag`), node identity (`IdMap`) and commit
content (`HgCommits`). Hashes do not compress, so Sapling assigns near-contiguous integers in
topological order; a flat segment is a run of consecutive integers, which compresses the whole
graph to O(merges). Master ids start at 0, non-master at 2^56, which keeps the main-line segments
long and stable. The design assumes the main branch advances by pushrebase.

`[I]` This is the strongest idea in the survey for clone/pull at scale, and it is a large
investment. It should be a later phase, gated on a benchmark showing our current clone cost is
actually the problem. Do not port `iddag.rs` (100k+ lines) wholesale.

Source: https://github.com/meta/sapling/blob/a1790df113c89dacdb25ff150030e5d92b7eb3c6/eden/scm/newdoc/dev/internals/SegmentedChangelog.rst

### 11. Content store separate from metadata, with manifest-based backup `[S]`

Perforce keeps its database under `P4ROOT` and versioned files in a depot directory; checkpoints
and journals cover only the database, and versioned files are backed up after the checkpoint.
GitLab's `gitaly-backup` restores server-side by reading a manifest and applying increments in
order; at 400 GB of Git data the backup command is often not viable. Unity's Jet separates
`basepath` metadata from `blobspath` blobs and allows a replica that holds metadata only.

`[I]` Gesta already separates objects from SQLite metadata and has sealed backups. The gap is
incremental restore: a manifest plus chunk-level increments plus checksums, restored
server-side, and a restore drill that runs on a schedule. A full-archive backup will not survive
a large repository.

Sources: https://help.perforce.com/helix-core/server-apps/p4sag/2024.1/Content/P4SAG/backup-recovery-concepts.html,
https://docs.gitlab.com/administration/backup_restore/restore_gitlab/,
https://docs.unity.com/en-us/unity-version-control/partial-replicas

### 12. Path-scoped ACL and read auditing `[S]`

Perforce's protections table grants `list/read/open/write/review/owner/admin/super` per path,
with deny rules, host CIDR and group support, and the table itself is versioned in a spec depot.
Its audit log records `date time user@client clientIP command file#rev`. Unity records an ACL per
object and has five audit levels, where level 4 logs every revision read.

`[I]` Gesta's tokens already carry path globs and branch globs. What is missing is deny rules,
versioned policy, and read auditing with retention. Enterprise buyers ask for read auditing
before they ask for speed.

Sources: https://help.perforce.com/helix-core/server-apps/p4sag/2024.1/Content/P4SAG/protections.set.html,
https://help.perforce.com/helix-core/server-apps/p4sag/2024.1/Content/P4SAG/auditing-user-file-access.html,
https://docs.unity.com/en-us/unity-version-control/security

## P1 - after the P0 core holds

### 13. File locking as a first-class primitive `[S]`

Perforce `+l` is an exclusive open enforced at the server, with typemaps, a global lock mode and
orphan-lock cleanup. GitLab implements exclusive locks through Git LFS and `.gitattributes`, and
its default-branch lock is a separate UI feature that only checks the merge-request author.

`[I]` Binary assets need a lock that is ours, keyed by `(repo, path, branch)`, with a lease/TTL,
orphan reclaim and an audit trail. An LFS lock API should be an adapter on top, not the
mechanism.

Sources: https://help.perforce.com/helix-core/server-apps/p4sag/2024.1/Content/P4SAG/commit-edge-file-locks.html,
https://docs.gitlab.com/user/project/file_lock/

### 14. Edge cache that is disposable `[S]`

Perforce's proxy is a read-only revision cache that rebuilds itself and needs no backup; its
edge server is the compute node near the user. Unity's proxy caches in 4 MB chunks with LRU and
evicts on low disk. Gitaly caches pack-objects with metadata in RAM and data on local disk,
deduplicating identical concurrent fetches, and caps in-flight RPCs per repository and
pack-objects per remote IP.

`[I]` A Gesta edge should be a read-only, rebuildable cache with an LRU and a disk watermark, and
it must never be backed up. Per-repository and per-IP concurrency caps are cheap and prevent one
monorepo from starving the server.

Sources: https://help.perforce.com/helix-core/server-apps/p4sag/2024.1/Content/P4SAG/chapter.proxy.html,
https://docs.gitlab.com/administration/gitaly/concurrency_limiting/

### 15. Publish consistency, RPO and RTO, not just "HA" `[S]`

Praefect states its numbers: one node down means RPO under a minute (async replication) and RTO
under 10 seconds (health check every second, 10 consecutive failures). Strong consistency writes
synchronously to healthy up-to-date replicas; distributed reads only go to up-to-date nodes; a
repository that changes faster than replication falls back to the primary.

`[I]` Gesta's `remote replicate` should publish the same contract. Reads only from an up-to-date
replica, writes synchronous to a healthy replica and async to a lagging one, and a documented
RPO/RTO per mode. HA must stay optional: single node remains the default.

Source: https://docs.gitlab.com/administration/gitaly/praefect/

### 16. First-class conflicts `[S]`

jj stores a conflict as an ordered list of trees with odd length, so five trees A,B,C,D,E mean
`A+(C-B)+(E-D)`. Content is computed lazily, recursing only into subtrees that cannot be resolved
by tree id. `flatten()` and `simplify()` cancel terms. A commit can therefore carry a conflict,
and rebase never fails because of one. The cost: Git tools cannot read jj's conflicts, so jj
materialises `.jjconflict-base-*` and `.jjconflict-side-*` files, and its "same change" rule is
lossy across a rebase round trip.

`[I]` This is a real UX win and a real compatibility cost. It belongs after the Git bridge is
solid, and it requires a materialiser plus a two-way conversion before it can ship.

Sources: https://github.com/jj-vcs/jj/blob/fcc66730f63476d316c3251766cd1c1730e33e53/docs/technical/conflicts.md,
https://github.com/jj-vcs/jj/blob/fcc66730f63476d316c3251766cd1c1730e33e53/docs/git-compatibility.md

### 17. Change ids and mutation records `[S]`

Sapling keeps a change id separate from the commit hash, and records mutations ("B was created by
amending A") with user and timestamp, exposed through `predecessors`/`successors` revsets. Its
MetaLog holds only light metadata; concurrent writes call an application-supplied merge function
and refuse to commit if the merge fails.

`[I]` A stable change id is what makes stacked commits and restacking work. Gesta's `revsets`
already exist; mutation records are the missing half.

Sources: https://github.com/meta/sapling/blob/a1790df113c89dacdb25ff150030e5d92b7eb3c6/website/docs/dev/internals/metalog.md,
https://github.com/meta/sapling/blob/a1790df113c89dacdb25ff150030e5d92b7eb3c6/website/docs/dev/internals/visibility-and-mutation.md

### 18. Versioned sparse patterns `[S]`

jj's sparse v2 puts patterns in the op store, referenced by `WorkingCopyPatternsId` from the
view, so `jj undo` can revert a bad `jj sparse set`. Sapling keeps a shared profile in the
repository at `.hg/sparse` with local overrides.

`[I]` Sparse configuration is state, not a local file. It should live where undo can reach it.

Sources: https://github.com/jj-vcs/jj/blob/fcc66730f63476d316c3251766cd1c1730e33e53/docs/design/sparse-v2.md,
https://github.com/meta/sapling/blob/a1790df113c89dacdb25ff150030e5d92b7eb3c6/eden/scm/lib/workingcopy/src/sparse.rs

## P2 - defer until measured

- **Filesystem virtualisation.** VFS for Git virtualises the tree through a Windows minifilter and
  a custom server protocol, requires a Git fork, and is Windows-only; Microsoft now recommends
  Scalar for new deployments. `[I]` Do not start here. Sparse checkout plus lazy blobs covers most
  of the need at a fraction of the cost. Source: https://github.com/microsoft/VFSForGit
- **EdenFS.** A privileged daemon with Windows ProjectedFS dependencies and known races. `[I]` A
  pluggable filesystem interface with an optional watcher is enough for now.
- **Revset optimiser.** jj runs 11 optimisation passes before evaluation, and its revset engine is
  80k+ lines. `[I]` Ship parser plus evaluation over the index first; add `heads_range` folding and
  filter internalisation only when a query is measured slow. A filter with no base set scans
  `all()` and will be catastrophic at scale.
  Source: https://github.com/jj-vcs/jj/blob/fcc66730f63476d316c3251766cd1c1730e33e53/docs/technical/revset-evaluation.md
- **Git LFS as a locking mechanism.** LFS solves large blobs, not million-file history; pointer
  files still occupy tree entries. `[I]` Keep LFS as an interop adapter.
  Source: https://github.com/git-lfs/git-lfs/blob/main/docs/spec.md
- **Single-file SQLite repository.** Fossil's one-file repository is elegant and wrong for a
  monorepo: it is a single operational and backup bottleneck. `[I]` Copy the immutable-artifact
  idea, not the packaging. Source: https://fossil-scm.org/home/doc/tip/www/concepts.wiki

## What not to copy

- Sapling's code. The repository is GPL-2.0; some files carry MIT headers but the project licence
  governs. Read it for ideas, do not port it.
- Perforce's per-site proxy fleet and per-edge backups. Cache is disposable.
- Praefect's mandatory PostgreSQL and three-node minimum. HA stays optional.
- Jet as a storage backend. Use an open object format.
- Colocated `.git` + native store by default. jj documents that colocated is slow with many refs,
  and its conflicts are unreadable by Git tools.
- Full-archive backups. Manifest plus increments plus server-side restore.

## Benchmark gap

`[I]` Every published number for million-file monorepos is a vendor claim. Gesta's own published
figures cover 100k files and 10k changesets; the headline table is 5,000 files and 200 changesets.
Before we claim anything about scale we should publish a reproducible harness: repository shape
(file count, directory count, depth, commit count, merge ratio, blob size distribution),
cold and warm cache, hardware, filesystem, p50/p95, and runs on Linux, macOS and Windows.

## Measured on this box (2026-12-18)

`bench/big_changeset.py`, median of 3 runs, before and after the commit-path work in this branch:

| Files | Before | After | Per file |
|---|---|---|---|
| 2,000 | 220 ms | 179 ms | 109.8 -> 89.7 us |
| 8,000 | 877 ms | 714 ms | 109.6 -> 89.2 us |

`strace -c -f` on the 2,000-file commit: `openat` 6,019 -> 19, `statx` 10,026 -> 2,026,
`fstat` 14,027 -> 8,028, `fcntl` 28,062 -> 16,064. The 4,007 failed `openat` calls (ENOENT on a
sidecar probe per object) are gone.

`bench/thresholds.py`: 33 thresholds, 0 over budget. `status` on 100k files 78.1 ms against Git's
79.1 ms.
