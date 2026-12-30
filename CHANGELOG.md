# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Every entry comes from a commit in this repository, and every version boundary is a commit that
changed the version in `Cargo.toml`. Nothing is dated by plan: a date is when the work landed. From
0.7.0 onward a version boundary is also a tag, and the release for that tag is built from the section
below.

Sections before 0.10.0 were written as freeform prose headings. They are presented here grouped under
the six standard categories, with the original text of every entry unchanged: the grouping is a
reading aid applied afterwards, not a claim about how the change was described at the time.

## [Unreleased]

### Added

- `POST /v1/changeset` supports guarded writes without a checkout, including atomic publication,
  explicit empty content and a `gesta@1` response. Stale heads and ambiguous paths are refused.

### Changed

- Release `0.25.0` is published from main `c82207a`; tag, checksum, attestation and installer smoke passed.

## [0.25.0] - 2026-12-26

### Changed

- `GESTA_MAX_CONNECTIONS` now clamps operator overrides at 1024 to bound thread and socket
  consumption on the thread-per-connection HTTP server.
- Git migration documentation now distinguishes native Gesta changeset IDs from preserved Git commit
  IDs, and adds a compatibility matrix plus a safe cutover rehearsal gate.
- Git parity gate now round-trips divergent branches, merge-parent edges, annotated tags and exact ref targets; native changeset IDs remain distinct from Git commit IDs.
- Git import/export now preserves committer identity, original message endings and commit signatures for byte-identical history. Exported merge trees follow first-parent lineage, keeping historical commit IDs and refs stable.

## [0.24.0] - 2026-12-23

### Added

- `gesta log --path` filters changesets to those touching the requested path (#858).
- `gesta store profile large` defers packing and vacuuming during routine garbage collection;
  use `gesta gc --inline` to run them immediately (#861).
- `gesta backup-remote verify [key|latest]` checks an off-site snapshot without replacing the
  live repository (#880).
- Git LFS locks can expire under a lease, and reclaiming a lock records the previous claim
  (#865, #869).
- An opt-in Linux CI job verifies commit, listing, status and integrity on a physical
  one-million-file fixture (#896).

### Fixed

- Sparse checkout preserves repository metadata and refuses to prune uncommitted edits.
  Explicit paths override the sparse scope but cannot escape the repository (#871-#876).
- Installers refuse prebuilt archives without `SHA256SUMS.txt` instead of executing an unchecked
  download (#902).
- Git LFS claims are transactional, and HTTPS LFS download links keep their scheme (#868, #895).
- `undo` refuses to cross the collected operation-log boundary instead of emptying the worktree
  (#890).
- Large history queries stay within the SQLite connection's parameter limit (#894).

### Changed

- Garbage collection prunes older operation history and reports the retained boundary;
  integrity checks validate the resulting bookkeeping (#886, #889).
- Backup creation compresses the snapshot before sealing and avoids unnecessary copy delays
  (#882, #883).
- Large history and remote reads use batched object fetches and faster ancestry and bisect
  lookups (#859, #863, #867, #881, #893).

- `gesta merge-base` answers in one pass over the parents it already read: the set of best common
  ancestors is the common ancestors nobody reaches directly, so the whole-ancestry walk per common
  candidate is gone (402 ancestor walks over a 400-commit shared line, 2 now). On a 1,000-commit
  history `merge-base main main` goes from 96.0 ms to 2.9 ms and `merge-base side side` from
  91.8 ms to 2.3 ms median; a branch point pair is unchanged at 3.3 ms.
- `gesta bisect` reads the parent table once for the whole range instead of asking for one row
  per step plus two full ancestry walks: a 500-candidate range over a 1,000-commit history answers
  in 6.3 ms vs 7.5 ms median over four interleaved rounds, and the cost no longer grows with the
  length of the history (1 candidate 10.5 ms, 500 candidates 6.2 ms, 999 candidates 5.9 ms).
- `bench/history_index.py` clears a leftover bisect with `bisect cancel` (the subcommand that
  exists) outside the timed region; it called a `bisect clear` that was never a command, so every
  timed run after the first measured a failed start.
- Object reads ask the `objects` row once for delta, group, sidecar and chunk placement instead
  of four queries plus a sidecar `open` that usually fails. On a 2,000-file commit: 222 ms to 177 ms
  (8,000 files 875 ms to 700 ms); strace `openat` 6,019 to 2,019, `fstat` 14,027 to 8,027,
  `fcntl` 28,062 to 16,062.
- Commit reads each file's current hash and next version in one query and prepares the rename
  check once per changeset instead of once per file; the newest-version query orders by version
  instead of relying on SQLite's bare-column `MAX(version)` pairing.
- `gesta ls` walks the tree and the submodule list in one merge-join and writes each entry
  straight to stdout, instead of building a vector of `(path, hash)` pairs first. A plain `ls`
  no longer formats a hash it will not print, and `--path` no longer rebuilds the prefix string
  per entry. On 100,000 files: `ls` 24.4 ms to 18.4 ms, `ls --long` 25.9 ms to 19.9 ms,
  `ls --path d0` 25.6 ms to 16.6 ms, output byte-identical.
- `gesta git pull` imports fetched packfiles directly instead of unpacking them to loose objects
  first. README and the git object module no longer claim packfiles are unsupported.
- The LFS batch endpoint checks the client's `transfers` list: omitting it still means `basic`, a
  JSON `null` is treated like omission, and any list without `basic` (including an empty one) gets
  `422` instead of a response naming an adapter the client never offered.

### Added

- Path and branch token scopes accept `!pattern` deny rules; denials win over allows regardless of order.
- Successful `GET /v1/file` reads are recorded in `.gesta/audit.log` with the exact path, so a read audit names which file a credential read.
- Container image: a two-stage `Dockerfile` builds the release binary and ships it on
  `gcr.io/distroless/cc-debian12:nonroot`; CI builds the image and runs its smoke test on a mounted
  repository.
- Approval policy in `<repo>/.gesta/policy.json`: `required_approvals`, `sensitive` globs and path
  `owners` are enforced for `gesta land` and for pushes on protected or unprotected branches; a
  malformed policy is refused instead of ignored.
- `gesta serve` serves SHA-256 repositories over the git protocol: the v0 and v2 capability
  advertisements report the store's `object-format`, zero ids and refs use the 64-character width,
  and pack/index checksums and tree traversal follow the format, so real `git clone` works over v0
  and v2.
- Per-repository rate limits: place a positive integer in `<repo>/.gesta/rate-limit` to allow that
  many requests per minute for that repository. Past the quota the server answers `429` with
  `Retry-After: 1` and a body naming the limit and retry wait; `/v1/health` is exempt, and each
  `--repos` mount enforces its own file.
- `gesta remote replicate --bidirectional` lets two writable stores follow each other: each side
  fast-forwards when behind, pushes commits the other lacks, and leaves diverged heads untouched
  while reporting `diverged`.
- `gesta serve --stdio` answers `git-lfs-transfer <path> upload|download` through
  `SSH_ORIGINAL_COMMAND`, serving LFS objects over the pure SSH pkt-line protocol (version 1);
  locking is not advertised.

### Changed

- HTTP clone of many small files is about 4x faster: restored files checkout in parallel, bundle
  objects decode in one transaction instead of one commit per object, and cross-file delta search
  skips bodies under 1 KiB that compression already handles.
- HTTP bundle streaming encodes objects one at a time instead of buffering base64 copies of the
  whole bundle in parallel, which kept every object twice and caused a Linux-sized clone to exceed
  the server's memory limit.
- HTTP clone and pull store incoming bundle objects whole instead of rerunning the cross-file delta
  base search for every object. On the Linux kernel's 96,728 objects that search found 20 bases
  while the clone spent 36 s on it; the kernel clone on 17/12 went from 78.4 s to 37.0 s with a
  cached bundle (86.4 s cold), exit 0, `fsck` reports 96,728 objects and 0 orphans.
- HTTP bundle decode compresses whole objects in bounded parallel batches (at most 128 objects or
  32 MiB) and decodes base64 straight from the line without a filtering copy. The same Linux clone
  went from 37.0 s to 25.8 s cached and 86.4 s to 73.5 s cold, `fsck` still 96,728 objects / 0
  orphans, and the remaining cold time is mostly the server building its bundle.
- Bundle compression uses zlib level 3 instead of the default 6. On the same kernel clone the
  server's bundle write went from 32.4 s to 18.4 s and the cold clone from 73.5 s to 54.9 s, while
  the cached bundle grew from 462 MiB to 483 MiB (4.5%) and the cached clone went from 25.8 s to
  26.9 s.
- HTTP bundle build reads objects across cores: one read-only SQLite connection per worker
  (up to 8, for stores on disk with at least 512 objects) cuts the Linux kernel's 96,728-object
  bundle preparation from 15.5 s to 6.0 s on 17/12, results still appended in hash order.

## [0.23.0] - 2026-12-17

### Added

- `gesta remote clone --sparse <patterns>` fetches only matching paths: the server filters
  versions, files and snapshot before compressing the bundle, so transfer shrinks with checkout.
  Works over HTTP and local paths, records the sparse scope, and refuses `s3://` remotes. Pushes
  from a sparse clone are not supported.
- `gesta serve --repos <dir>` serves every immediate subdirectory as `/<name>/`, each with its own
  `.gesta/auth`, access log and audit forwarder. Root repository is unused in this mode; plain
  HTTP only.
- `gesta serve` proxies git smart-HTTP endpoints of configured submodule child repositories.
  List `<url> <path>` pairs in `<repo>/.gesta/submodules`; a request whose git endpoint base ends
  in a listed url is answered by that child repository with the same tokens and audit rules, so a
  clone with `--recurse-submodules` fetches the child's objects from the same server. A listed
  child that is missing answers 404 instead of falling back to the parent.
- `gesta mount <target> --remote <url> [--branch <rev>] [--token <t>]` mounts a revision from a
  `gesta serve` instance without cloning it first. The NFS driver reads `/v1/tree` once and fetches
  each file from `/v1/object` on its first read, caching it under `.gesta/cache/objects` of the
  current repository (or current directory). `/v1/tree` now includes each file's recorded `size` so
  the mount can answer `getattr` without fetching bytes.

### Fixed

- `pull` and `clone` (local, HTTP, S3, hardlink) record blame as pending instead of rebuilding every
  path on arrival; blame ranges are built the first time a path is read. On the 100,000-file fixture
  warm `remote clone` dropped from 20.8 s to 12.8 s (user 14.5 s to 7.6 s, same directory tree).
- `gesta ls` reads a branch head from the packed tree instead of walking the changeset chain.
  Measured on the 100,000-file fixture, `ls` went from 95.6 ms median against git's 13.4 ms
  (7.12x) to 24.5 ms against 14.8 ms (1.65x, 11 interleaved rounds, 16/12/2026).
- On Linux, the NFS mount option list now includes `addr=127.0.0.1`; newer mount helpers refuse
  the loopback mount with "didn't pass remote address" without it.
- `forge push` refuses a non-fast-forward branch update locally unless `--force` is passed. The
  receive-pack protocol has no force bit: git decides on the client whether to send an update whose
  new tip is not a descendant of the old tip, and the server only checks that `old` matches what it
  holds. Sending the update with the remote's current id was therefore an implicit force push;
  `--force` now opts in explicitly with the same request `git push --force` sends.

## [0.22.0] - 2026-12-16

### Changed

- `status` over 100,000 files now measures 78.1 ms median (p10 72.0, p90 85.9) against git's 79.1 ms
  (p10 72.3, p90 83.5), 0.99x over 21 interleaved rounds on `instabox-grover-hermes`. The previous
  0.21.0 measurement on the same fixture was 117.0 ms against 77.5 ms (1.51x). The directory walk now
  stats each entry through the readdir directory handle instead of collecting `PathBuf`s and statting
  them on parallel threads; `stat_in_parallel` and `STAT_THREADS` are removed. `ScannedFile.mode` is a
  borrowed `Cow`, and the compact walk entry avoids the per-entry tuple allocation. The 150 ms budget
  is unchanged.

## [0.21.0] - 2026-12-16

### Added

- `cache_patch` (store schema 16) overlays a packed stat cache instead of rewriting it: a watched
  scan which sees edits writes one row per touched path, and `deleted=1` masks a packed base row.
  A clean read merges the sorted base and sorted patch in one pass without expanding the base into a
  100,000-entry map. `gc` drops patch rows left without a packed base.

### Changed

- `status` over 100,000 files is inside its 150 ms budget: 117.0 ms against git's 77.5 ms (1.51x;
  150.5-157.2 ms before this change). With `gesta watch` running it is 33.6 ms (0.45x git's
  75.3 ms), and 35.1 ms after one edited file. Lookups in the packed blob use binary search
  (`PackedStats::get` and `lower_bound`). A patch holding more than a quarter of the base (min 1024
  rows) is dropped so the next clean scan rebuilds the blob in full.

## [0.20.0] - 2026-12-16

### Added

- `copies` is a lazy derived kind: an added path whose content already exists unchanged at another
  path in the first parent is reported as a copy (`from`, `to`, `similarity` 1.0), and the result is
  cached in `derived_data` at version 1. `gesta derived copies <changeset>` reads it.
- `skip_list` is a lazy derived kind storing the first-parent ancestors at distances 1, 2, 4, ...;
  deriving it fills the missing first-parent chain. `ancestor_at_distance` answers the nth ancestor
  from those lists (`gesta derived skip_list <changeset>` reads the stored list).
- `renames` is the first lazy derived kind: `detect_renames` at the default 0.5 threshold caches its
  result in `derived_data` (JSON, version 1) and reuses it on later reads; other thresholds are
  computed directly and not stored. The kind declares `ParentNeed::None` so deriving it never walks
  the parent chain, and cache writes are best effort so a read-only store still answers.
- Watched commits: `changeset create` uses a running `gesta watch` journal to re-hash only dirty
  paths and answers the rest from the worktree cache, instead of walking and statting every
  tracked file. A directory event rescans only that directory subtree, refreshing its cache rows
  from stat hits and dropping entries that disappeared; a journal overflow, a directory with no
  readable walk, a missing cache entry for an existing tracked path, or no watcher falls back to
  the full scan; file modes are preserved for unchanged tracked paths and read for changed or new
  ones. `bench/watch_commit.py` checks both paths.
- Sparse checkout over the read API: `GET /v1/tree?rev=&path=` returns the same `(path, hash)`
  listing `gesta ls --json` prints, and `gesta fetch-tree <rev> --path <prefix> --dest <dir>
  --remote <url>` fetches only that subtree's missing blobs through `/v1/object` into
  `.gesta/cache/objects`. No changesets or store database are written, path and metadata escapes
  are refused before any write, and the second run moves no bytes.

## [0.19.0] - 2026-12-16

### Added

- Derived data registry (store schema 15): each derived kind declares its parent need, state and
  version, and stores one value per `(kind, version, changeset)` in `derived_data`. Blame is the
  first registered kind and is written eagerly when a changeset is computed; `gesta derived <kind>
  <changeset>` resolves lazy kinds by deriving missing ancestors once, then returns the cached value.
- Read API and client mode: `gesta serve` now answers `GET /v1/log`, `/v1/history`, `/v1/blame`,
  `/v1/diff`, `/v1/grep` and `/v1/merge-base` with the same JSON the local `--json` form prints,
  built by the same function; `gesta --remote <name|url> <read command> --json` asks a remote
  directly without cloning, taking the URL and token from the configured remote or
  `GESTA_REMOTE_TOKEN` for an ad-hoc URL. A token scoped to paths or branches is refused with 403
  on these endpoints and directed to `/v1/file`. New local command `gesta merge-base <a> <b>`.
- `gesta store encrypt|decrypt|status` encrypts the store at rest. The database is converted to
  SQLCipher (AES-256-CBC pages with an HMAC-SHA512 tag each), every file in `.gesta/objects` and
  `.gesta/chunks` is sealed with ChaCha20-Poly1305 under the same passphrase, and opening an
  encrypted store requires `GESTA_STORE_PASSPHRASE`; without it commands exit 4. Backups of an
  encrypted store stay ciphertext and need the store passphrase for `verify-backup` and
  `restore-repo`, plus `GESTA_BACKUP_PASSPHRASE` for the backup file itself. `store status` reports
  `plaintext` or `encrypted` without opening the database.

## [0.18.0] - 2026-12-15

### Added

- `git import` now keeps annotated and signed tags. A tag object is stored byte for byte in the new
  `tags.git_tag` column (store schema 14), and `git export` writes it back when the commit hash still
  matches, so an SSH or GPG signature made in git survives the round trip and `git verify-tag` still
  answers. When the exported commit hash differs, the tag is repointed at the new commit and its
  signature block is dropped while the tagger and message stay. Lightweight tags and tags created by
  `gesta tag` remain plain refs.
- The HTTP client retries a `503` when the server holds the write lock past its timeout. It reads
  `Retry-After` (default 1 s), retries up to three times with a 10 s cap and returns the last `503` if
  the store is still busy, so a push waits instead of failing while a concurrent write drains.

### Changed

- `gesta status` walks a wide tree in parallel. When sixteen or more directories are pending, four
  threads read directories instead of one; on the 100,000-file fixture the walk dropped from 52 ms to
  21 ms and the full scan from 103 ms to 79 ms. In 21 interleaved rounds against `git status` the
  median was 121.1 ms against 81.6 ms (1.48x), within the 150 ms budget on the 4-vCPU test box; the
  same fixture measured 237.2 ms and over budget on the busier `hermes-work` box the day before. The
  threshold table and both pages carry the new measurement and its box.

## [0.17.3] - 2026-12-15

### Changed

- The Windows binary now links the static C runtime. `release.yml` builds
  `x86_64-pc-windows-msvc` with `RUSTFLAGS: -C target-feature=+crt-static`, so the import table
  names only system DLLs: `VCRUNTIME140.dll` and the eight `api-ms-win-crt-*` stubs are gone, and a
  machine without the Visual C++ redistributable starts `gesta` anyway. WinFsp is still needed to
  mount and is delay-loaded, so a missing install fails at `mount`, not at startup. The archive grows
  by 123 KB (10,033,664 -> 10,156,544 bytes). A new step, `Check the Windows import table`, reads the
  table of the built `gesta.exe` and fails the job if either name reappears, so the guarantee is
  measured on each release instead of assumed.

## [0.17.2] - 2026-12-14

### Changed

- `winfsp` 0.13.2 -> 0.13.3, which replaces `paste` with `pastey`, the maintained fork, following
  `SnowflakePowered/winfsp-rs#62`. `paste` was the only crate in the graph carrying `RUSTSEC-2024-0436`,
  an unmaintained-dependency warning with no vulnerability and no fixed version, so the gate had to
  accept it by name. It is no longer in the graph: `cargo tree -i paste --target all` finds no such
  package, `cargo audit` scans 192 crates and prints nothing, and the allowlist in `bench/gate.py` is
  now empty rather than carrying an entry whose reason had left. Nothing in gesta's own code changed,
  and the Windows mount is unchanged at the API level; the only target that compiles this dependency is
  `cfg(windows)`.

## [0.17.1] - 2026-12-14

### Fixed

- A deleted file no longer disables the packed `status` path for good. `prune_cache` removed rows from
  `worktree_cache` and left `cache_pack` behind, so the blob named a tree that no longer existed, every
  later scan called the cache stale, and no blob was ever written again; the rows and the blob now leave
  in one transaction and a later scan rebuilds it. `gc` also drops `tree_pack` rows whose tree no branch
  names, which used to grow by one per commit with no read able to reach them, and a `cache_pack` whose
  count no longer matches the rows. Measured on a 600-file store: after deleting five files the blob read
  `(600, 54614)` against 595 rows before the fix and `(595, 54159)` after the rebuild; two commits left
  two `tree_pack` rows and `gc` now leaves one. The `prune_cache` test had been passing without pruning
  anything because its rows carried no `cache_version`; it now inserts one and asserts the fixture reaches
  the scan.

## [0.17.0] - 2026-12-14

### Changed

- `status` answers from a packed blob instead of reading the rows: a 100,000-file tree reads in
  **201.8 ms** where 0.16.2 read 302.4 ms over 21 interleaved rounds (p10 174.0, p90 230.6), **1.50x**.
  `cache_pack` holds the worktree cache and the committed tree as one BLOB each, written in path order
  when the cache is stored, and the scan walks it with a cursor that only moves forward instead of
  building a map of 100,000 rows as `String` paths and hex hashes. The rows stay and remain the
  authority: a blob that fails one of its own checks (magic with a format digit, exact count, strictly
  increasing paths, a length that lands on the last entry) is rejected whole and the read falls back to
  the rows, and a store under 512 cached files keeps reading rows because a second copy would cost more
  than it saves. The committed tree is packed the same way. The schema is now version 13 and a store
  from an earlier version gains the table on open. Measured 14/12/2026 on box hermes-work, 4 vCPU:
  `git status` on the same tree reads 116.2 ms, so the command is 2.04x git and still over the 150 ms
  budget, and `GESTA_PROFILE=1` reads `cache pack: packed=true store=0 ms, sort walk 12 ms` with
  `hash_file calls 0`. A test builds a blob-backed store, edits one file, adds one and removes one, and
  checks the packed answer against the row answer path for path.

## [0.16.2] - 2026-12-14

### Added

- `changeset create --hunk PATH:N` records only the hunks a caller names, so one finished edit in a
  file can be committed while a second edit in the same file stays in the checkout. `N` is the number
  `gesta diff` prints. The recorded blob holds the committed bytes with the named hunks replaced, the
  file on disk keeps every hunk, and the next `diff` or `status` reports the hunks left out as still
  uncommitted. A `staged_files` row marks the path so the stale-snapshot guard, which otherwise
  refuses a snapshot whose file moved on, lets the deliberate difference through; the schema is now
  version 11 and a store from version 10 gains the table on open. Measured 13/12/2026 on a two-edit
  file: naming `f.txt:1` committed `two changed` and left `six changed` pending, and naming the
  remaining hunk afterwards committed it, with `git`-style bytes on both commits.

- A store that `gc` vacuums while it holds more than 8 MiB is rewritten at 4096-byte pages instead of
  512. On the 100,000-file fixture the same data is 44 MiB instead of 55 MiB, and `gesta status` reads
  it in a median 134.2 ms instead of 147.9 ms over 21 runs, because eight times fewer pages are
  fetched for the same rows. A page size cannot be changed while the log is in WAL, so the rewrite
  leaves WAL for its duration and returns to it before the checkpoint. A store below the threshold
  keeps the 512-byte pages that hold thirty mostly empty tables in 15 KB.

### Fixed

- A push that met a store lock held past `busy_timeout` answered `500: database is locked`, which reads
  as a defect in the server, and a push through the bundle route answered `400 Bad Request`, which reads
  as a broken bundle. The store's busy error now keeps its own classification at the HTTP edge: the
  changeset route, both bundle routes and every route that derives its status from the handler error
  answer `503` with `Retry-After: 1`; every other store failure still answers 500. `busy_timeout` is also
  configurable with `GESTA_BUSY_TIMEOUT_MS` (default 30000, raised to 100 when lower). Measured
  13/12/2026 with the timeout at 800 ms and a writer holding `BEGIN IMMEDIATE` for three seconds: the
  push waited 0.8 s and answered 503, and the same push landed once the lock was released
  (`bench/lock_wait.py`, second phase).

- A signed commit exported from gesta came back unsigned and under a different name. `git import`
  parsed the commit body and rebuilt it from the columns it stores, which had no place for `gpgsig`,
  so the signature line was dropped and the hash changed: a source commit `9cc41f9...` exported as
  `fc08cfe...`. The import now keeps every header git wrote and the columns do not hold in
  `changesets.git_extra`, and the export splices them back where git wrote them, only when the
  rebuilt body hashes to the commit they came from. A signed commit round trips byte for byte and
  `git verify-commit` still verifies it; a changeset edited after import exports unsigned rather
  than carrying a signature over different bytes.

### Security

- The store database and its side files were created with whatever the process umask allowed, so on a
  machine with a permissive umask every other account could read the whole history, and a store that
  `git import` wrote at 0644 stayed readable after the import. Opening a store now removes the "other"
  bits from `.gesta/gesta.db`, its `-wal` and `-shm` files, and the `.gesta` directory itself: a fresh
  `init` reports 0770 for the directory and 0640 for the database, a directory an older build left at
  0755 becomes 0750, and group access is kept because a shared checkout has one group. This is not
  encryption: the pages are still SQLite plaintext, and `docs/limits.md` now says so, side by side with
  what a sealed backup does instead. Measured 14/12/2026 with the built binary: a fresh store reports
  `0o770` and `0o640`, and a directory and database set to 0755 and 0644 report `0o750` and `0o640`
  after one `gesta status`.

## [0.16.1] - 2026-12-13

### Fixed

- Two pushes prepared against the same head could both land, and the branch kept the second one. The
  `Expect-Head` check added in 0.16.0 ran in the handler before the body was read; the bundle was then
  applied by a separate call that read the branch, stored the objects and moved the ref. A second push
  landing in that gap moved the branch to a head the first push had not contained, and the first
  changeset became unreachable with every command answering exit 0. Measured 13/12/2026 with two
  clones on one store and a proxy holding the first push three seconds: on 0.16.0 both answered exit 0
  and the branch ended on the later head; now the push that arrives second is refused with exit 6 and
  `remote branch main is at ... which this push does not contain; pull first`, and the first push's
  changeset stays reachable. The decision moved into the transaction that writes: `apply_bundle_checked`
  compares the expected head, requires the new head to descend from the old one through `ancestors`,
  and only then commits, so a refusal leaves nothing behind. The old rollback is gone, and with it the
  ability to undo a push that landed in the meantime.
- The push bundle was applied in a `DEFERRED` transaction. Under WAL a deferred transaction reads
  first and upgrades to a writer; if another writer committed between the read and the upgrade, the
  upgrade returns `SQLITE_BUSY` immediately and `busy_timeout` does not apply. A push that lost that
  race answered 400 `database is locked` instead of reaching the head comparison. The transaction is
  `IMMEDIATE` now, so the race costs a wait and then an ordinary head mismatch.
- `POST /v1/bundle/stream` - the chunked route, which is what a push over a megabyte becomes - had a
  copy of the receive logic that checked the header and performed no ancestry check at all, so a
  chunked push could take a branch back to a head that did not contain it. Both routes now call
  `apply_bundle_checked`. The test walks the streaming path with a bundle whose head is unrelated to
  the branch's head, requires the head to be unchanged, and fails on the 0.16.0 code (assertion at
  `src/transport/http/tests.rs:1784`).
- `status`, `changeset create`, a refused cherry-pick and a delete printed a path as the bytes it has.
  A file named `line1\nline2.txt` printed as two lines, the second without a status letter, and
  `evil\x1b[31m.txt` reached the terminal as colour; both are legal names, so a repository can hold
  them and every reader that splits lines sees a different file list than the one that exists.
  `support::quote::path` follows git's `core.quotePath`: a plain name is unchanged, a name with a
  control character, `"` or `\` is wrapped in double quotes with C escapes. `--json` is unchanged,
  because the encoder already escaped those characters.

## [0.16.0] - 2026-12-13

### Added

- A push states the head it was prepared against, and the server applies it only if the branch still
  holds that head. `remote push` sends `Expect-Head: <changeset>`, or `-` for a branch with no head
  yet, on the same request as the bundle; `POST /v1/bundle` and `POST /v1/bundle/stream` compare it
  against the branch before reading the body and answer 409 naming both heads when it moved. One row
  read and no writes, against the old path, which decoded the whole body, stored every object, moved
  the ref, rolled it back and then explained itself in terms of ancestry. Measured 13/12/2026 with
  two clones on one store: both read `csb6db2f8f641a`, the first push landed `csc95109f0eb6e`, and the
  second, held at a proxy to make the order deterministic, was refused with `remote branch main is at
  csc95109f0eb6e but this push was prepared against csb6db2f8f641a`, leaving the remote on
  `csc95109f0eb6e` over `csb6db2f8f641a` and nothing else. A tee proxy recorded
  `Expect-Head: cs44fdbbdc33dd` on an ordinary push, so the header is sent by the client and not only
  read by a test. No flag: a push has no use for a lease that differs from the base its bundle was
  built on, and a caller who needs one has `remote pull` followed by the same command.

### Changed

- A refused push exits 6 with error code `Conflict` instead of 2. Exit 2 says the command is wrong,
  and the command was not: the same one succeeds after a pull. `Conflict` is a status of its own with
  the advice that applies, so a script can tell a lost race from a mistyped argument, and from a
  network or token failure, without reading the sentence.

## [0.15.0] - 2026-12-13

### Changed

- Committing a pending changeset whose files no longer match the working tree is refused instead of
  recorded. A changeset is a snapshot of the moment `changeset create` ran, and committing it after
  an edit stored the older bytes while `commit` answered exit 0: measured on 0.14.1, `create`, edit
  `a.txt`, `commit cscd4f8cf21add` printed `committed ... (1 file(s))` and `show HEAD:a.txt` returned
  the line from before the edit. `status` warned about the drift and the commit ignored the warning.
  The check is `changeset_out_of_date` in `src/cli/cmd_repo.rs`: one stat per file the changeset
  names, a read and a hash only for a file whose size or modification time moved, so the cost is
  proportional to the changeset, not the repository. A file whose stat moved is read and hashed
  through its attribute plan, so a CRLF working tree under a `text eol=lf` rule hashes to the same
  name as the LF object and is not refused. The refusal names up to five paths, says what
  would be recorded, and offers the way out (`gesta changeset create` again). The changeset stays
  pending and nothing is written. A path the changeset names that the disk no longer has is not
  evidence of drift: it is indistinguishable from a server-side write (`POST /v1/changeset` carries
  its own content and never touches the disk), so the check compares only files present on both
  sides. A deletion is still visible afterwards, as a deletion. The message `status` printed for the
  same case, `Commit or discard them`, was advice that now fails, so it names the two commands that
  work.

### Added

- `docs/decisions.md` closes with the design compared against Anthropic's Scion, principle by
  principle: what this repository already does, the gap measured rather than asserted (the push path
  checks fast-forward but sends no expected head, so it is not yet a compare-and-swap), the four
  changes taken from it in order, and the four it declines with the reason for each.

## [0.14.1] - 2026-12-13

### Fixed

- Repository discovery treated any directory named `.gesta` as a repository root, including the key store `~/.gesta`: every path under `$HOME` then counted as inside a repository, `gesta status` in an empty subdirectory answered `no such table: repo_state`, and it left an empty `gesta.db` behind. The marker is a store that holds rows now, the same test `repo_db` already applied, so both `status` and `serve` refuse a directory that merely carries the name and write nothing into it.
- `gesta_log` was the one MCP tool that answered with a bare JSON array instead of the object every other tool returns, so a client validating `structuredContent` against `docs/json-contract.md` refused it. It answers `{"schema":"gesta@1","count":n,"changesets":[…]}` now. The CLI still prints the array, because `jq '.[0]'` is how people pipe it, and the `limit` argument still cuts the list after the filtered rows.
- `gesta revert` accepted only a full changeset id: `revert HEAD`, `revert main` and the prefix `gesta log` prints each answered `no such changeset`, while `show`, `ls`, `archive` and `merge` resolve the same forms. It goes through `resolve_rev` at the CLI edge now, prints the id it resolved, and `revert_changeset` still receives a concrete changeset id.

## [0.14.0] - 2026-12-12

### Added

- `gesta attach <dir>`: imports the `.git` beside a checkout the way `git import` does, but in place and without rewriting a single file. It records the imported head as the checkout's, so no diff is reported against a tree nobody changed, adds `.gesta/` to `.git/info/exclude` rather than the tracked ignore file, and writes every later commit back into `.git` as it lands. Re-running it imports whatever `git` gained since; on a 5,001-file checkout the first run took 527 ms median over three repositories, and `git status --porcelain` and `git fsck --strict` were both silent afterwards.
- `gesta checkpoint save|list|restore`: records the working tree where it stands without touching it, and writes it back without moving the branch head. `--session` (or `GESTA_SESSION`) tags a run; `--note` says why. 4.5 ms with one changed file and 2.9 ms when nothing moved and the save is refused.
- A checkpoint is a manifest of the tree, not a changeset. Saving one adds a row to `checkpoints` only, so a snapshot no longer shows up in `gesta changeset list`, in `gesta_fix`, or as a pending change, and `restore` rewrites only the files whose bytes differ from the snapshot.
- MCP: `gesta_checkpoint`, `gesta_checkpoint_list` and `gesta_checkpoint_restore`, and a checkpoint taken before every write tool (`gesta_fix`, `gesta_commit`, `gesta_branch_switch`, `gesta_stash_save`, `gesta_stash_pop`, `gesta_undo`, `gesta_redo`) whether or not that tool then succeeds. The catalog is 25 tools.

### Fixed

- The `checkpoints` table was first added to the migration body while the store schema stayed at 8, so a repository written by any 0.13.x build skipped the body and `gesta checkpoint save` there answered `no such table: checkpoints`. The schema is 10 now, and a 0.13.3 store gains the table in place. A table from the unreleased schema 9 (which held a changeset id) cannot be turned into a manifest, so it is dropped rather than migrated: no 0.14.0 release ever wrote one.
- A checkpoint taken over paths the previous one already listed was reported as "nothing to checkpoint" and dropped, so appending to a file the session had already recorded lost the state the checkpoint exists to keep. A save is now refused only when the manifest matches the last snapshot of that session exactly, and the manifest is hashes of the whole tree, so a file that changed is a different checkpoint even if its path was already listed.
- `gesta checkpoint` read and wrote the execute bit through `std::os::unix`, so the crate stopped compiling for Windows as soon as the checkpoint code reached the release matrix. Both calls sit behind `#[cfg(unix)]` now, with the Windows half that says what that platform does instead: a file runs by its extension, so no manifest entry is ever `x` there.
- The README claimed a commit costs 13x git's at 500 files and 7x at 2,000. Measured again with seven commits per side: 1.16x at 100 files, 1.35x at 500, 2.13x at 2,000. The old figure timed a different command.

## [0.13.3] - 2026-12-12

### Added

- A `resources/read` answer carries `_meta` with the object hash (`gesta/blob`) and the changeset it came from (`gesta/changeset`), so a client can tell two revisions of one path apart without parsing the URI; a `gesta://changeset/` read answers `ttlMs` of one hour because that snapshot never changes, while head and branch reads answer zero and are revalidated by that hash.
- `resources/subscribe` and `resources/unsubscribe`, with a watcher that sends one `notifications/resources/updated` per change and none for a commit that leaves the watched bytes alone. Measured commit to notification: 243 ms median over seven commits, which is the 250 ms check interval plus under 7 ms of work.

## [0.13.2] - 2026-12-12

### Added

- Shallow fetches over protocol v2: a client that asks for `--depth` gets `fetch=shallow` advertised, the pack cut at the requested depth and the boundary commits named in `shallow-info`.
- Partial clone filters and `wait-for-done`: `blob:none`, `blob:limit=<n>` and `tree:0` drop the objects they name before the pack is written, while a directly wanted object survives the filter that omitted it.
- `forge push` over ssh: the same dialogue `forge pull` already ran, with `git-receive-pack` on the other end.
- `serve --stdio` answers git's protocol on stdin and stdout for an sshd forced command, and receives a push on that same pipe.
- `serve --read-only` refuses every write route with 403, including `git-receive-pack` over http and stdio, while clone and fetch stay open.

### Fixed

- A pack export whose offsets pass 2 GiB writes the 64 bit table a v2 index needs instead of refusing the object.
- A cold bundle is built once for concurrent `serve` callers rather than once per caller.
- `serve --stdio` bounds a request at 64 MiB and a pack at 512 MiB instead of reading to end of input.
- A chunked request body whose bytes arrived with the headers no longer loses them.

### Changed

- `bench/gate.py` runs `bench/docs_policy.py`: a tracked plan, study or page unreachable from `AGENTS.md` fails the gate, and eleven pages were removed rather than described.
- `docs/status.md` carries one measured 100,000-changeset number, 200.5 ms median over interleaved rounds against a 250 ms budget, instead of three.
- The README claims the new transports invalidated are corrected.
- The gate checks that a read-only replica refuses writes.

## [0.13.1] - 2026-12-11

### Fixed

- The per-object inflate ceiling is the size the object declares, not a flat gigabyte. The flat number
  refused a 1.1 GiB git blob on `git import` with advice to raise the ceiling, while a 1.2 GiB file
  cloned over HTTP never came near it because it is stored as 9,156 chunks. Both readers now read the
  header first and allow one byte past the declared size, so a real 1.1 GiB blob imports and an object
  that declares 8 bytes and inflates to 64 KiB is refused at the ninth byte.

### Changed

- `docs/speed.md` records that the 709 to 727 ms `status` figure for a 97,000-file store was the ranking
  view plus the cache load rather than the walk: a store built to the same shape, 97,181 files in 6,318
  directories, reads 181.6 ms median. The kernel store itself was not re-measured and the page says so.
- `docs/releases.md` states that requiring the gate is a ruleset setting rather than a code change, since
  `gate.yml` already runs on `pull_request`, and that enabling it also refuses direct pushes.

## [0.13.0] - 2026-12-11

### Added

- `gesta_history` is an MCP tool: every version of one path, newest first, following renames. It answers
  with the same structure `history --json` prints, from the same function, so a client reading `versions`
  over the protocol and from the command is holding one shape and not two. Read-only, so a client can run
  it without asking. The tool set is 22 and the commands reachable through MCP go from 16 to 17.

### Fixed

- `remote` clear-token no longer depends on the close-time checkpoint to erase a token. `VACUUM` rewrites
  the database, but in WAL mode the pages it replaces are still in the log, and the erase only completed
  because closing the last connection checkpoints. `store::vacuum` now runs the vacuum and a `TRUNCATE`
  checkpoint as one operation, and the test that scans the directory for the marker fails if that line
  is removed.
- A chain of trees stays in the twenties: 120 commits on a small repository measured 22 links, and the
  32-link boundary after which `status` falls back to the view is a guard rather than a limit anything
  reaches. The same 100,000-file store at twelve links reads 124.7 ms, so chain depth is not what the
  command spends its time on. Recorded because the alternative reading, that the shortcut only helps a
  one-link chain, is what an evaluation of this repository concluded and it is wrong for a different
  reason than it looked.
- `docs/speed.md` claimed a 58.2 to 18.7 ms commit from disabling the close-time checkpoint. It does not
  reproduce: measured with each binary against its own repository, 60.0 ms against 81.5. Both figures
  are now in the page along with what made the first pair wrong.
- `install.sh` installs a version written without the leading `v`. `GESTA_VERSION=0.12.3` built the
  download URL from a tag that does not exist (`v0.12.3` is the tag) and then asked cargo for
  `--tag 0.12.3`, so both the archive and the source fallback failed while the release had the
  asset. The tag segment is now tried both ways and the checksum file comes from the one that
  answered.

## [0.12.3] - 2026-12-10

### Fixed

- `status` on a branch whose tree chain has more than one link merges the chain in a single pass instead
  of ranking every candidate row through the `branch_tree` view. The previous repair read the one tree a
  branch names, which only applies to a tree nothing has committed on top of yet: eight commits on a
  500-file repository is eight links, so any repository with history took the view. Measured on a
  four-link 100,000-file tree, interleaved: 148.4 ms through the view, 131.1 ms through the merge. At
  one link the same command reads 125 ms.
- The README badge said `zencli%2Fgesta`, the account that used to own the repository.
- `docs/releases.md` ended with the same sentence twice, left by an edit that appended instead of
  replacing.

### Changed

- The macOS workflow tests on `macos-15-intel` instead of `macos-latest` and no longer asks for
  `macos-13`. Both labels left jobs `queued` for hours with no runner, which kept the whole workflow from
  concluding; it had not completed since 09/12. The cost is stated where it applies: no test runs on
  Apple silicon, because this repository cannot get an arm64 runner.

## [0.12.2] - 2026-12-10

### Added

- `GESTA_MAX_CONNECTIONS` names the connection ceiling. `serve` refused the 129th socket with `503`,
  and 128 was a compile-time constant: the number a deployment needs depends on how long its requests
  run, which this code cannot know. The variable is read once at startup; a value that is absent, zero
  or unparseable keeps 128, because a server that refuses every connection reads as down. `/v1/metrics`
  reports the ceiling in force as `max_connections`.
- `status` on a large tree reads the branch's tree directly when the branch's tree chain has one link,
  instead of going through the `branch_tree` view. The view ranks every candidate row with
  `ROW_NUMBER() OVER (PARTITION BY branch, path ORDER BY depth)` and sorts the result, which costs 148 ms
  at 100,000 files against 48 ms for the same rows read from the tree the branch names. With the result
  vector's capacity taken up front, `status` at 100,000 files measures 125 ms median against its 150 ms
  budget, where it was 175 to 190. The test compares the shortcut against the view row for row and
  asserts the fixture actually has a parentless tree.

### Changed

- `docs/speed.md` says what a commit actually spends its time on. Most of the 13.6x is the close-time
  checkpoint, not the delta and blame work the page credited: four binaries built from one tree measured
  58.2 ms as shipped against 18.7 ms with the checkpoint removed. The change itself is not in this
  release, because disabling the checkpoint leaves a cleared credential readable in `-wal`.
- `docs/speed.md` also carries the root cause of `status` at 100,000 files running over budget. The
  committed tree costs 148 ms inside `sqlite3` with no gesta code in the path, because `branch_tree` is
  a recursive CTE that assembles the tree from its chain; the flat table it unions in holds no rows
  since the tree became a value. Naming that here is the point: it is a schema change with an
  invalidation rule, not a pragma.

## [0.12.1] - 2026-12-10

### Changed

- The gate's "no panic path in production code" step walked the two files directly in `src/` and
  skipped the 123 under `src/store`, `src/repo`, `src/cli`, `src/transport` and `src/support`, so it
  reported zero while five panic paths were in the tree. It now walks the whole tree, skips `tests.rs`
  (a test module included under `cfg(test)`), ignores a match that follows `//` on its line, and cuts
  a file at `#[cfg(test)]` or `#[cfg(all(test, ...))]`, which it previously missed in `safe_write.rs`.
  Planted `unwrap` fails it; removing it passes.
- Three panic paths it then found are gone rather than allowlisted. `derive_key` returns an error when
  the HMAC output is not 32 bytes instead of asserting it, and the hook runner reports a missing pipe
  instead of expecting one, so a commit that has already started a hook cannot abort inside it.
- Every GitHub Action moved to the current major and stayed pinned by commit SHA: `checkout` v7.0.1,
  `upload-artifact` v7.0.2, `download-artifact` v8.0.2, and the attestation step from
  `attest-build-provenance@v2` to `actions/attest@v4.2.2`, which is the action the platform's own
  documentation now shows. The older pins predated the `pull_request_target` checkout fix that v5.1.0
  backported as breaking, and the artifact actions were two and four majors behind.

## [0.12.0] - 2026-12-10

554 commits after 0.11.2: 71 features, 225 fixes, 36 performance changes, 60 documentation commits
and 34 bench commits. The entries below are the ones a user can feel; the rest are in
`git log v0.11.2..v0.12.0`.

### Added

- A branch names a tree instead of copying one. Committing after a long history used to copy the whole
  parent tree; a branch now records a tree id plus an overlay, so the cost of a commit follows the size
  of the change and not the size of the branch. Store schema 8.
- `remote replicate <remote> --branch <name>` follows an origin and serves a drop-in clone, publishing
  under the origin's own branch name.
- The MCP surface went from 12 tools to 21, so a whole session can be driven over the protocol: branch
  create, switch and list, stash save, list and pop, undo, redo and the operation log. Every top-level
  command is mapped in `docs/mcp-coverage.md` to a tool or a written reason it stays CLI-only; 16 of
  the 66 commands travel through MCP.
- Forge REST support for pull requests, CI and branch protection on GitLab, Gitea and Gitee, with a
  live write against GitLab and Gitee.
- Revsets, so a branch can say what it adds: `date:`, `branch:`, `author:` and set operators over
  changesets.
- The verbs a git user reaches for: `gesta archive`, `gesta describe`, `gesta format-patch`,
  `gesta name-rev`, `gesta shortlog`, `gesta reflog` and `gesta clean`. A patch from `format-patch`
  is accepted by `git apply`, and `describe` prints the shape `git describe` prints.
- `git import --pulls N`, so a pull request can be read without push access to the fork.
- macOS mounts a branch over loopback NFS, in CI, on both Apple targets.
- A tag's name and target can be signed with Ed25519 and verified without a service.
- `changeset create` and `status` record changes natively on Windows and macOS, using the platform's
  own event source rather than polling.
- A global `--quiet`.
- `SHA256SUMS.txt` is attached to the release, and both installers verify it before unpacking. This is
  the first release that carries one, so `install.sh` and `install.ps1` on 0.12.0 and later refuse an
  archive whose checksum does not match, and neither falls back to building from source on a mismatch.
- Every archive carries SLSA Build Level 2 provenance from `actions/attest-build-provenance`, checkable
  with `gh attestation verify`.

### Changed

- `status` no longer builds the checked-out tree to answer a question about a few paths. It asks the
  checkout table about the paths that are missing, which is 0.8 ms for three paths against 244 ms for
  the whole tree on a 97,399 path store.
- On 100,000 files, `status` measures **191 to 210 ms**, which is **over** the 150 ms budget the
  previous release claimed: the 149 ms figure was measured on 06/12 and does not reproduce on this
  container. `bench/thresholds.py` records the row as `OVER`.
- Every GitHub Action in this repository is pinned by commit SHA rather than by tag, so a retargeted
  tag cannot change what runs in a job that holds `contents: write`.
- The release workflow writes and uploads `SHA256SUMS.txt`, confirms the archive count, and reads the
  assets back from the API instead of trusting its own upload.
- Documentation figures are re-measured rather than carried forward: `docs/speed.md`, `docs/limits.md`,
  `docs/thresholds.md` and `README.md` now state numbers taken on 10/12, and where an older figure
  could not be reproduced the page says so instead of keeping it.
- `git export` writes packfiles with `OFS_DELTA` entries instead of one loose object per object:
  6,789,346 bytes for a 100,000 file tree against git's 6.5 to 6.6 MB, and a 40 revision history of
  one file packs to 25,779 bytes against git's 14,724 where the same export without deltas was 447,087.
- `fsck` on 20,000 objects went from 8,214 ms to 91 ms by answering one question instead of two.
- `git import` of 20,000 files went from 252 s to 29 s.

### Fixed

- A repository written by a newer gesta is refused instead of opened. `migrate` compared `user_version`
  to `SCHEMA_VERSION` in one direction only, so an older binary read a newer store's tables as if they
  were its own shape. It now answers `store-too-new`, exit 1, HTTP 409, with a message naming both
  numbers.
- The orphan sweep asks in id terms, where its indexes apply, instead of by hash.
- A directory the walker skips is named rather than silently dropped, and a `changeset create` with
  nothing to snapshot says which convention directories were skipped.
- Every checkout writes through `write_safe`, so a symlinked parent is refused instead of followed.
- A refusal is a document: four commands printed prose before refusing, and an agent reading the exit
  code saw a success.
- The audit log says `refused` when the reply was 403, and the parity step runs the script it names
  rather than a neighbour.
- `--json` on a command without a JSON form is refused before the command runs.
- `--once` on replication compares the head before the fetch, so a round with nothing new says
  unchanged instead of replaying the bundle.
- Clap's debug assertions are no longer able to hide a broken positional order: `remote token add`
  declared `role` at index 1 under a required positional, which panicked every debug build and no
  release build.
- One scratch directory per process, removed at exit: the test harness had left 41 GB and 47,000
  directories behind across runs.

## [0.11.2] - 2026-11-22

### Fixed

- The installer's prebuilt path could not succeed on any machine: `install.sh` asked for
  `gesta-<platform>` where the release carries `gesta-<version>-<platform>.tar.gz`, got a 404, and fell
  through to building from source. On a machine without Rust that read as "this tool does not support
  my machine", which was wrong. Five defects, all in `try_prebuilt`: `VERSION` defaulted to `main`, a
  branch with no release assets; the asset name carried no version; the archive extension was set
  inside `platform()`, which runs in a command substitution, so the caller saw an unset variable; the
  downloaded archive was installed as if it were a binary; and the tag's leading `v` was left on the
  filename, where the release does not have it. `install.ps1` carried the same defect independently,
  asking for `gesta-<platform>.exe` and never unpacking the zip. Both now ask the API for the newest
  tag, build the name the release actually writes, unpack it, and install the binary found inside.
- `bench/installer.py` and a gate step that runs it: six static checks on both scripts, plus a live
  check that the published release carries the name the installer builds. It skips rather than fails
  when there is no network, because a runner without egress should not report a defect.

## [0.11.1] - 2026-11-22

### Fixed

- `git export` into a bare repository left `HEAD` on `refs/heads/master`. The ref was written
  correctly, every object was present, `git ls-tree` and `git show` both answered correctly, and
  `git clone` reported an empty repository. Two causes: HEAD was written before the export knew which
  branches existed, so it could only guess `main`, and it was written to `<root>/.git/HEAD`, which is
  right for a working tree and wrong for a bare repository where the git directory is `<root>`. HEAD
  is now written after the refs, from the branch that was actually written, into the git directory the
  repository really has.
- A differential test read both tools, and the missing export check is what found the above. Every
  benchmark in the tree asked whether gesta did what gesta meant to; `bench/parity.py` was named for
  parity and called git zero times. `bench/differential.py` plays one scenario twice, once with each
  tool, and reads both results back with the git binary: same paths, modes, sizes and blob ids, the
  same bytes through `git show`, a deleted file absent from both, and a clone of each compared file
  for file.
- The differential test now also exports a branch not named `main`. `main` is the branch that happens
  to match the guess `git init --bare` makes, so the original check would have passed before the fix
  and proved nothing. With the HEAD write reverted, the run is 5/7 and both clone checks fail.

## [0.11.0] - 2026-11-22

### Added

- `gesta forge push <url> <branch>` sets a branch on GitHub, GitLab or Gitea with no git binary
  installed. A push is three HTTP requests and this makes all three: read the advertisement from
  `info/refs?service=git-receive-pack`, post the command list and a pack to `git-receive-pack`, and read
  the `report-status` that comes back. Pushing to a forge used to export a bare repository to a
  temporary directory and run `git push` in it, which cost a process and a full copy of the tree on
  every push.
- Nine unit tests for the parts that decide right from wrong: an advertisement parses into refs and
  capabilities, a ref the remote does not hold answers `None` so the command carries zeroes, an HTML
  login page is reported instead of read as a repository with no branches, the capabilities land on the
  first command only, a rejected ref keeps the remote's own reason, a failed unpack is not overturned
  by an `ok` line that follows it, and a silent remote is a failure rather than a success.
- `bench/forge_push.py`, and a gate step that runs it: a store is served over HTTP, pushed to with the
  forge client, then cloned with real git and its file contents compared. A push that moves a ref
  without delivering the objects looks successful from every angle except reading the file back.
- `docs/forge.md`, which states what is verified (the local cycle, end to end) and what is not (a push
  to github.com, which needs a token and a network).

### Changed

- `docs/git-parity.md` no longer lists the forge ecosystem as something nothing here replaces. What is
  left is the other direction: bringing a repository down from a forge still uses the remote bundle
  protocol or `git clone`.
- The same document said disk is 14.9x on a tree of tiny files. That figure comes from a benchmark
  where git has run `gc --aggressive` and this tool has run `VACUUM`; measured with both sides fully
  compacted it is 5.6x.

## [0.10.1] - 2026-11-22

### Added

- A hook written for `.git/hooks` runs at the matching point. This tool's own hook takes precedence;
  when there is none, the git one runs and `hook list` says `from git` rather than `absent`. `pre-land`
  has no git equivalent, so it never reaches into `.git/hooks`.
- A git submodule survives an import and an export as a pointer. Import records a tree entry with mode
  160000 as a subrepository pinned to the child commit, and export writes it back as a gitlink.

### Changed

- Thirteen benches that asserted behaviour but were in no gate step now are, and two step names that
  had been duplicated for a while are distinct: `gate.py secrets` and `gate.py worktree` had been
  running only the first of two steps each.

### Fixed

- Import dropped every tree entry with mode 160000, so a repository with a git submodule lost the
  submodule and nothing reported it. Including the entry without also skipping it when reading blobs
  then failed the whole import with a message about an object that lives in another repository.
- `three_way` failed with `FileNotFoundError` on a runner without svn, which reads as a defect in this
  project. It now skips, naming what is missing.
- `docs/storage.md` led with 14.9x for a tree of 1000 tiny files. The ratio does not follow from the
  numbers printed beside it (856 against 103 is 8.3x), and the measurement counted the working tree on
  both sides and compared this tool mid-WAL against a packed git. Measured properly: 5.6x.
- `bench/object_format.py` asserted that a SHA-256 repository is refused, which was true before the
  tool read and wrote them. It went red the day the code improved.
- One em dash in `bench/backup_remote.py`, from a paste. The project's rule is a plain hyphen and was
  unenforced; the gate now refuses an en or em dash and any CJK character in a tracked file.

- `stash pop` put a hunk back at the top of the file when it was not the first hunk of the diff.
  `apply_hunk` used the hunk's ordinal as a line index, and the bench only ever took the first of two
  hunks near the end of a file, which is the one cell of the grid where an ordinal and a line number
  agree. A hunk in the middle of a file now goes back where it came from, and the span it replaces is
  cleared rather than inserted beside, which was growing the file by a line on every pop.
- `worktree remove` deleted a directory holding uncommitted work and exited 0. That work exists only
  on disk, so removing the directory loses the only copy with nothing to notice it. It is now refused
  unless `--force` is given, and the refusal names the count and the flag.
- The registry entry was deleted before the refusal could happen, so a refused removal left a
  directory that no later command could remove: `--force` answered "no worktree at ..." while the tree
  was still there. The lookup no longer unregisters.
- A test fixture keyed its directory by process id, so every test in `worktree` shared one directory
  and `remove_dir_all` deleted a directory another test was using. The suite failed about one run in
  three on a test unrelated to what was being changed.

## [0.10.0] - 2026-11-22

### Added

- `stash save --hunk <path>:<n>`, repeatable, takes one hunk and leaves every other edit in the file.
  The number is what `gesta diff` prints, and `diff` now prints numbered hunks: `line_diff` reported
  every change in a file as one block, so two edits a hundred lines apart came out as a single hunk
  and there was no way to name either of them.
- The dangerous half is the same as `--path`, one level finer. Taking hunk 1 and then restoring the
  file from the branch head throws hunk 2 away as well, silently. The file left behind is the original
  with only the taken hunks reverted, and the bench asserts the remaining edit is byte for byte what
  it was.
- `pop` knows the difference now. A hunk entry is stored as `path#number` with the hunk's own text,
  and pop used to write that into a file named `f.txt#1` while leaving the real file untouched, which
  made restoring look like it did nothing.
- `bench/stash_hunk.py`, eight checks, a gate step.
- `submodule add`, `init` and `update` each had `git` hardcoded. Pointing them at a child of our own
  kind gave `fatal: repository ... does not exist` on add and `fatal: not a git repository` on update,
  which are true statements about the wrong problem: the directory is a perfectly good repository of
  another kind.
- A child's store is copied whole with `VACUUM INTO` rather than replayed changeset by changeset. A
  submodule clone is the child's repository, not a summary of it, and a translation step is somewhere
  an object or a blame range can go missing.
- `submodule add` records the child's head as the pin. It used to write `commit: None` unconditionally,
  which is why `status` said `unpinned` for every submodule ever added and `update` had nothing to
  return to.
- `restore_at_changeset` writes a working tree from a changeset id. `restore_worktree` takes a branch
  name, so a pin resolved as a branch gave `no such branch: cs...`.
- `bench/submodule_own.py`, eight checks, a gate step.

## [0.9.0] - 2026-11-22

### Added

- `stash save --path <p>`, repeatable, sets aside only the named files. This is the non-interactive
  form of `git stash --patch`: a caller that knows which files it is working on says so, instead of
  picking hunks from a prompt nothing can answer.
- The bug this had to fix is severe and silent. `stash save` resets the whole tree to the branch head,
  so a path filter that narrowed the save without narrowing the reset stashes one file and then throws
  away every other edit - the work is gone, the stash does not hold it, and nothing reported an error.
  The reset now touches only what was taken.
- An empty `--path` means the whole working set, which is what `save` always meant, so both forms share
  one implementation rather than one of them drifting.
- `bench/stash_path.py`, eight checks, a gate step. The check that matters is that an unnamed file
  keeps its edits and an unnamed new file stays on disk.
- `git import` records the format it read, so a SHA-256 repository's names are 64 characters and the
  store can say so. `gesta stats` prints it, with the length spelled out, because a reader comparing
  an id against `git rev-parse` needs to know which length they are looking at.
- The HTTP capability advertisement stays `object-format=sha1`, and the attempt to make it follow the
  store was reverted after measuring it. This server puts its **own** changeset names on the wire (`cs`
  plus twelve hex characters), not git object ids, so telling a real client `sha256` made it parse those
  names as 64-character ids and answer `invalid ls-refs response`. The advertisement reports what is
  served, which is the only thing it can honestly report.
- Serving a SHA-256 repository over the protocol is therefore still not done, and the reason is now
  specific rather than a note: the names on the wire would have to be git oids, and they are not.
- `bench/protocol_format.py`, four checks, a gate step.
- The set is now `pre-changeset`, `pre-commit`, `post-commit`, `pre-land`, `post-checkout`,
  `pre-push`. Three were new; two of those turned up bugs in wiring that already claimed to work.
- **`pre-land` never ran on `branch merge`.** It was called from `land_branch`, which is the review
  queue's path, so a repository that installed the hook and merged branches directly had a guard that
  was listed as installed and did nothing. A `branch merge` is a landing: the change stops being
  private there.
- **`changeset create --json` skipped `pre-changeset` entirely.** The JSON path had its own copy of
  the create logic and the hook was only in the text path. Every agent and every bench in this
  repository uses the JSON form, so the hook was tested by nothing that could have noticed.
- `pre-push` and `post-checkout` are new, wired into `remote push`, `branch switch` and `worktree add`.
- `bench/hooks.py`, ten checks, a gate step. Each installs a real program that appends its own name to
  a file and counts the name before and after the action, because a declared hook that never runs is
  the failure this is for. Two checks assert refusals stop the action rather than warn.
- A changeset is immutable and the thing worth saying about it usually arrives afterwards: which ticket
  it closes, who reviewed it, why it was reverted. `notes add <changeset> -m <text>` attaches that text
  beside the changeset rather than inside it, so the changeset keeps its hash and every reference to it
  keeps working.
- One note per changeset, replaced rather than appended. A list would need ordering and merging nobody
  asked for, and the second note is almost always a correction of the first.
- A note against a changeset that does not exist is refused rather than stored: a row nothing can read
  back hides the typo in the id instead of reporting it.
- `bench/notes.py`, eight checks, a gate step. The check that matters most asserts the changeset is
  byte for byte what it was before the note was attached.
- Two branches cannot be checked out in one directory at once, and the alternative - clone the
  repository again - duplicates every object and then has to be kept in step by hand. `worktree add
  <path> <branch>` makes a second working tree whose `.gesta` is a **file** naming the first one's
  store, the way git marks a linked worktree with a `.git` file. One database, two trees, so a commit
  in either is immediately visible in the other.
- A working tree's branch is a property of the tree, not of the repository. `current_branch` read one
  row out of the store's shared state, which can only describe one tree: before this change a commit
  made in a linked worktree landed on **`main`** instead of on the branch the worktree was created
  for. Each tree now records its branch in `.gesta-branch`, and `open_repo` installs that answer for
  the rest of the process. A repository with one tree never writes the file, so nothing changes for it.
- `worktree remove` deletes the files the tree wrote and nothing else. The first version used
  `changeset_files`, which holds what a changeset *changed*, so it would have deleted only the files
  the last commit touched and left the rest of the checkout behind; it walks the branch tree now. A
  file the store never wrote stays, and the directory itself only goes when it is empty.
- The store is never touched by `remove`. The branch, its changesets and every object remain.
- `bench/worktree.py`, seven checks, a gate step.
- `gesta bisect run <command>` answers every question by running the command, adopting git's exit
  code convention: 0 is good, any other code is bad, and **125 means skip**. The skip case is the
  one that matters - a changeset whose build does not compile must be dropped from the range without
  being reported as an answer, or the search names a commit that was never tested.
- A command that cannot be started at all is an error, not a verdict. `sh: not found` is not evidence
  that a changeset is bad.
- Each verdict is printed as it is decided, because the useful part of an automated search is which
  changeset first failed, not only the final name.
- `bench/bisect_run.py`, six checks, a gate step, including the skip case and the assertion that the
  working tree is back at the branch head afterwards.
- The previous entry refused the format by name. That was the honest half of not supporting it, and
  it is now replaced by support: `git import` reads a `--object-format=sha256` repository and
  `git export` writes one, and a round trip reproduces the original commit hash exactly.
- The length of a name is the whole problem, and it is not in one place. `HashKind` travels on `Repo`,
  and `parse_tree`/`build_tree` take it as an argument because the raw hash is 20 bytes under SHA-1
  and 32 under SHA-256 and the entry does not record which. A parser that assumes 20 reads the first
  twelve bytes of a SHA-256 hash as the next entry's mode, which surfaced as "tree entry has no mode
  separator" on a tree git had just written correctly - an error naming the wrong thing.
- `object_hash_with` computes the name under a given format, and `Repo::object_hash` picks the
  repository's. The free `object_hash` stays as the SHA-1 default for callers with no repository in
  hand, so a test fixture keeps its meaning.
- The protocol still advertises `object-format=sha1`. Serving a SHA-256 repository over HTTP needs
  the capability negotiated per repository and the ref advertisement to carry 64-character names, and
  that is not done here.
- `bench/sha256_repo.py`, nine checks, a gate step. It makes a real repository with real git, imports
  it, exports into a fresh SHA-256 repository, and lets `git fsck` and `git rev-parse` judge the
  result. A SHA-1 round trip runs beside it, because every change here is on a shared path.
- `gesta serve` answers the git-lfs batch API and the object route, so a tree holding a pointer can
  be resolved by a client that speaks LFS. Both sit under the same prefix as the repository, so one
  auth decision covers them.
- The `href` in a batch response is a path rather than an absolute URL. The request carries no host
  and no scheme, and inventing one produces a link that is wrong behind a proxy or on a non-default
  port; a client resolves a relative href against the endpoint it called.
- A missing object is reported inside a `200` batch response, not as an HTTP error, because one
  absent oid must not fail the other ninety-nine. An `upload` for an object the store already holds
  gets no actions block, which is a different answer from missing: a client reading "missing" for an
  upload retries forever.
- `gesta git export` writes the three-line pointer instead of the payload when the store kept the
  object in the sidecar, and `gesta git import` resolves it back. The export path used the text
  reader, so a binary export failed with the store's own hash as the error message - one check in
  `bench/lfs.py` exists for that alone.
- `bench/lfs.py`, ten checks, a gate step. It exports a 5 MB payload to a real git repository, reads
  the blob back through `git cat-file` to prove it is text, then drives the batch API against a real
  server and compares what the download link serves against what was committed.
- `.gitattributes` carries `large` and `small` beside its line-ending rules, and a path marked
  `large` goes to the sidecar whatever its size. `-large` sends it back. Text needs this as much as
  a binary does: a 20 MB generated JSON belongs outside the database for the same reason.
- Before this, the only trigger was the 4 MB threshold, which is a guess about a file the writer
  already knows the shape of.
- `backup-remote push|list|pull|prune` uploads an existing store backup to S3-compatible storage.
  The archive is sealed with ChaCha20-Poly1305 before it leaves the process; the key is
  HMAC-SHA256 over a random salt, using the primitive `support/secrets.rs` already had.
- The passphrase comes from the environment and never from the URL or from inside the sealed file,
  so a bucket that leaks gives away nothing but bytes.
- Prune keeps a count rather than an age: a schedule that is forgotten still leaves the old files
  behind, and a schedule that runs leaves ten copies is enough.
- Name resolution is milliseconds, not seconds. Five pushes inside one second wrote the same key and
  the bucket held one backup, so prune had nothing to remove and the test found it.
- A request carrying `Git-Protocol: version=2` is answered with the capability list instead of
  refs, and its POST is read as `command=ls-refs` or `command=fetch`.
- `ls-refs` honours `symrefs`, `unborn` and `ref-prefix`, and names HEAD first.
- A fetch that named haves and did not say `done` gets an `acknowledgments` section; one that
  said `done` gets `packfile`.
- `read_pkt_lines` now walks past `0001` and `0002`, the v2 delimiter and response-end.
- `bench/protocol_v2.py` forces a real client to v2 and clones and fetches.
- The server advertises `multi_ack_detailed` and answers it: an `ACK <sha> common` per commit
  the client has, `ACK <sha> ready` for the last one, then a final `ACK <sha>` before the pack.
  A client that did not negotiate it gets the `NAK` it expects.
- `bench/multi_ack.py` drives a real clone and two fetches and reads git's own packet trace to
  confirm all three ACK forms arrived.
- `gesta key rotate` archives the key in use under a name that names it, then makes a new one.
  Nothing is re-signed: a signature names the public key it was made with.
- `gesta key generate` records the key as active, so a repository that never rotates still
  answers which keys were ours.
- `gesta key list` shows every key and which one is active.
- `gesta verify` names a public key this repository has never recorded.
- `bench/key_rotate.py` checks that an old signature still verifies after a rotation.
- `audit.log` now holds commits, sign-offs, key rotations and pushes, not only what the server
  decided about a request. The same lines go to a configured collector.
- `bench/audit_local.py` does each action over a real socket and reads the line back.
- `gesta submodule add <path> <url>` writes a `.gitmodules` entry; `init` clones missing ones at
  their pin and `update` moves them to it. A pin may be the short id from `git log`.
- `submodule status` reports clean, dirty, behind or missing for each one.
- The parent's walk skips every submodule checkout. Without that, the child's files were recorded
  as the parent's and a change in the child looked like a change here.
- `bench/submodule.py` checks all of it, including that the child's files never reach the parent.
- `gesta remote token rotate <name>` replaces the secret and keeps the role, path scope, branch scope
  and name. The old secret is refused from the next request, because the server re-reads the auth file
  on every request.
- `token add` accepts the `approve` role.
- `bench/token_rotate.py` presents both secrets to a running server instead of comparing the file, and
  the gate runs it.
- `gesta branch protect <name>` makes a push to that branch need a sign-off, and
  `gesta changeset approve <id> --by <reviewer>` is the sign-off. Both live in the store, so a clone
  carries the rule.
- A new `approve` role may read and sign off and may not write. A reviewer holding a write token is
  the failure this prevents.
- An approval from the credential that is pushing does not count.
- A refused push leaves the branch where it was. The import used to move it before the gate ran, so a
  rejected push had landed.
- A server with no tokens refuses a push to a protected branch and says so, because an anonymous
  pusher cannot be told apart from a reviewer.
- `bench/branch_protect.py` drives a real git client for six checks; the gate runs it.

### Changed

- `gesta git import` now reads `objectformat` from the repository's config and refuses anything other
  than `sha1`, naming the format and the conversion. Before this, pointing the importer at a SHA-256
  repository reported a missing object, which is the same message a corrupted store produces - so a
  reader went looking for damage instead of a format mismatch.
- This is a refusal, not support. Reading a SHA-256 repository means 64-character oids through the
  store, a different hash length in every pack trailer, and `object-format` negotiated in the
  protocol. There are 24 places in this code that assume a 40-character oid, and each one is a silent
  wrong answer rather than a compile error, which is why the work has not been done in one commit.
- A repository with no `objectformat` line keeps git's default and opens, so a hand-made bare
  repository is not caught by the guard; `bench/object_format.py` checks that beside the refusal.
- `bench/object_format.py`, seven checks, a gate step. The fixture is made by real git with
  `--object-format=sha256`, not by writing a config by hand.
- 1,000 files of seven bytes cost 856 KB, which is 14.9x git's 103 KB. The figure in the docs was
  6.6x and had been wrong for months, because nobody re-ran it after blame moved from one row per
  line to ranges.
- The cost is not the object store - 1,000 identical bodies dedup to one row. It is five tables of
  one row per path at about a hundred bytes each.
- Storing hashes as 32-byte blobs instead of 64-character hex measures 11% and is deliberately not
  done: the value is a `String` through the whole storage layer and the change reaches about fifty
  call sites, which is not worth 11% on a tree already at 18x its floor.
- `bench/tiny_files.py`, `bench/hash_size.py`, and a `storage-cost` gate step that fails above 18x.
- The walk collects paths, then stats them over four threads in contiguous slices. At 100,003
  files the stat phase went from 78 ms to 24 ms and a whole `status` from 205.6 ms to 183.4 ms,
  which against `git status` is 3.63x to 3.19x.
- Below 512 files the walk keeps its serial loop: the thread spawn costs more than the stats.
- `bench/stat_parallel.rs` is the measurement that chose four threads. Two left the filesystem
  idle, eight spent more on handoff, and a locked queue measured 31 ms against 24.
- An object of 4 MB or more is written to `.gesta/objects/<aa>/<rest>` and its row keeps only
  the name and size. An inline blob that size is copied by every backup, VACUUM and page read.
- Both readers ask the sidecar first, so nothing above the store knows which shape an object
  has. `fsck` reports a sidecar object whose file is missing, which is the one inconsistency
  the change adds.
- `gesta show` writes bytes rather than text. It went through the text reader, so showing any
  binary file failed with a message about UTF-8, which the sidecar test found.
- `bench/sidecar.py` checks the whole path with a 4.5 MB file.

### Fixed

- A file renamed with no edit had every line credited to the commit that moved it. Two causes, and
  fixing either alone left it broken: `commit_one` deleted the old path's blame rows because from
  inside the loop a rename and a deletion look identical, and the new path has exactly one version so
  there was nothing to diff against even when the rows survived.
- A rename is now told apart from a deletion by asking whether this same changeset added the same
  content under another path. A real deletion still drops its rows, so `blame_ranges` does not grow a
  permanent entry for every path that ever existed - the two decisions look the same from inside the
  loop and pulling one way breaks the other.
- The rows to inherit are found through `rename_history`, the same walk `gesta history` prints, so
  the two commands cannot disagree about what counts as a rename. That walk returns this path first
  and the earlier names after, so the oldest is the last entry; taking the first returns the path
  itself and puts the reader straight back on the one-version branch this exists to avoid.
- `gesta history` was already correct, which is why a unit test of the store's bookkeeping missed
  this: the chain printed `main.py <- app.py` while blame on `main.py` named the rename. The check
  that catches it drives the binary.
- `bench/blame_rename.py`, six checks, a gate step. It also asserts that a deleted file keeps no
  blame rows, because that is the half a careless fix breaks.
- `merge_base` returned a single best common ancestor, which is right for an ordinary fork and
  wrong for a criss-cross: two branches that each merged the other, then diverged again. There are
  two bases, neither reaches the other, and picking one silently discards what the other carried.
  The merge reported success and a change was gone.
- `merge_bases` returns the whole set, and the merge recurses - two bases merge into a virtual base,
  then ours and theirs merge against that. `merge_base` stays as the single-answer wrapper for
  callers that can only diff against one, so the truncation is visible at each call site.
- The first fixture written for this was not a criss-cross, and the test said so: it returned
  `["a1", "b1"]` where `["m1a", "m1b"]` was expected, and those answers were correct for the graph
  that had been built. Making each merge a parent of both new tips is what turns the shape into one.
- The detector paired deletions with additions by a line-similarity ratio against 0.5 - a heuristic,
  and the wrong tool for the case that matters most: a file renamed with no edit. Equal content
  hashes are the same file with no judgement needed, so the exact pass now runs first and takes the
  pair out of the similarity pass.
- A rename plus a heavy rewrite stays below the threshold and is reported as a delete and an add.
  That looked like a bug until git was run on the same shape: `log --follow` reports one commit, not
  two, because git's default is 50% and this case is under it. The test now pins both directions,
  including the one where finding nothing is correct.
- `bench/renames.py`, five checks, a gate step.
- `show --json` printed the file's bytes and called it JSON. A caller piping into a parser got
  the file's contents where an object should be, and had no way to tell.
- The body is `content` when it is UTF-8, and `content_base64` when it is not, with `binary`
  saying which. A body that is not UTF-8 cannot be a JSON string at all.
- `--json` now reaches `cmd_show`. The flag was declared and dropped on the way, so it read as
  an option that did nothing rather than an option that failed.
- `show` without `--json` still writes the bytes untouched, which is what a pipe into a file
  expects, and the check pins that too.
- `git import` now builds the blame chain for every path. It wrote `file_versions` and never
  `blame_ranges`, so `blame` answered `never committed` for every file an import brought in
  while `history` found versions for the same path.
- The chain is walked oldest first. Comparing only the newest version against nothing, which is
  what the per-commit path does, attributed a whole file to the last changeset that touched it.
- `resolve_rev` accepts `HEAD`, a git commit id or its abbreviation, and an unambiguous prefix
  of a changeset id. A `vN` label resolves with a path and is refused with the form to use.
- `history` prints the changeset id in its second column instead of the file version's content
  hash, which looked like a commit and resolved to nothing.
- `bench/revisions.py` takes each spelling from real output and feeds it to another command.
- `.gitattributes` support for line endings. `text` normalises to LF in the object, `eol=lf` and
  `eol=crlf` decide what the working tree gets, and `-text` or `binary` stores bytes unchanged. Read
  from `.gitattributes` and from `.gesta/attributes`, with the last matching rule winning.
- `ignore attr <path> [--json]` says which rule decides how a path is stored and checked out.
- `diff --to <branch>` without `--from` compares against that revision's parent instead of the empty
  tree. `--from ""` still asks for the whole tree.
- `review --json` prints one parseable document instead of text.
- A push that deletes a branch deletes it. The empty-pack path used to answer `ok` without doing
  anything, so git printed `- [deleted]` for a branch the server still had.
- `changeset create --path` limits a snapshot to named paths, so two agents in one checkout do not
  record each other's work under their own name.
- Measured to 100,000 files: the write stays flat at 13 ms while `git add` plus commit goes from
  15.6 to 100.2 ms. The scan is slower than `git status` at that size, so the whole path is slower
  here, which the documentation says plainly.
- `status` at 100,000 files went from 388.0 to 299.6 ms by removing a sort that no caller read,
  which is 5.23x to 4.04x against `git status`.
- `bench/many_writers.py` measures 100 concurrent writers; every one lands a commit and fsck is
  clean.
- A commit no longer rewrites the file's whole blame table. On a 10,000 commit history the write
  went from 47.1 to 29.4 ms, and the growth over 100x history from 3.47x to 2.08x.
- `bench/long_history.py` measures a commit against the length of the history.
- Every authenticated request and every refusal is one JSON line in `.gesta/audit.log`, read with
  `gesta remote token audit --refused`. A log that held only successes never showed what was tried.
- A token can be scoped to named branches with `--branches`, so a write token for one branch
  cannot rewrite another. A refused push leaves no branch behind.
- A token removed while the server runs stops working on the next request, without a restart.
- `gesta backup`, `gesta verify-backup` and `gesta restore-repo` copy and restore the whole
  store: every branch, tag and blame range, taken through SQLite's backup API so a repository being
  written still produces a consistent file. Restoring verifies first and keeps the old store until
  the new one opens.
- `gesta serve` speaks the git upload-pack and receive-pack protocols, so `git clone http://host/git/repo` works with a
  plain git client and no gesta binary, and a plain git client can push. Full pack on the way out,
- `git export` writes the timezone the commit was imported with, so every commit keeps its git name
  through an import and export. It wrote `+0000` for everything, which gave every exported commit a
  different id: 0 of 97 survived on this project's history, 97 of 97 after the fix.
- `bench/harness/compare.py` measures three repository shapes instead of one, and reports each shape
  before the pooled figure. Measured: 0.75x on a small tree, 1.00x on deep paths, 0.67x where
  deletions are involved. One shape was one sample, and the three do not agree.
- `gc` groups loose text objects into shared compressed streams, 50 to a group and sorted by size.
  Measured on 11,225 files: 69.2 MB before, 51.4 MB after. Each object keeps its own row, hash and
  identity, so `fsck`, `gc` and a partial read stay simple; only the body moves.
- `git import` writes `file_versions`, so blame, `grep --history` and the history secret scan work
  on an imported repository. It wrote only `changeset_files` before, which left every per-path
  question over time unanswerable and silent about it.
- Secret scanning at commit time. A changeset whose content looks like a credential is refused and
  nothing is written; `secret scan [--history]` answers the same question for the tree and for every
  stored version. Rules are a pattern plus a per-rule entropy floor, findings carry a fingerprint that
  does not move with the line number, and `.gesta/secret-allowlist` covers the fixtures a project
  needs to commit.
- `bench/scale.py` measures the scan and the write apart, because one figure for both hid a flat
  write behind a growing scan. Measured: the write costs 1.28x more in a repository 16x larger.
- `prune_cache` asks whether any path disappeared before reading the whole table back.
- Storage measured against a packed git for the first time: 72.8 MB against 37.4 MB on 11,301 files,
  so 1.95x rather than the 10.2x the parity document had been carrying. That figure predated the blame
  rewrite; the table is now 1.2% of the database and objects are 82%.
- `bench/disk.py` measures the two stores with both at their best, using `git gc --no-detach` because
  a plain `git gc` detaches and returns before it has packed anything.
- The remaining gap is cross-file compression, measured at 1.50x by joining the objects into one
  stream. Raising the zlib level changes nothing (47.3 MB at level 6, 47.2 at level 9).
- `git fetch` now honours the client's `have` list: every object those commits reach is left out of
  the pack. On a sixty file tree with one file edited, a full fetch is 7662 bytes and a fetch carrying
  a `have` is 1739.
- `read_pkt_lines` stopped at the first flush, which dropped every `have` a fetch sends after its
  `want`s. A server that read the list therefore behaved exactly like one that ignored it.
- `bench/fetch_negotiate.py` measures both requests on the wire against a real server, and compares
  the edit against what `git pack-objects` charges for the same change. The gate runs it.

## [0.8.1] - 2026-11-20

### Added

- `gesta serve` posts each audit line to a collector configured in `.gesta/audit-url`, with the bearer
  token in `.gesta/audit-token` so the URL never carries a credential.
- Delivery is queued and drained on a background thread: a dead collector cannot slow a request, and a
  full queue is counted rather than grown.
- `bench/audit_e2e.py` runs the real server against a real collector.
- The release workflow builds six targets: linux x86_64 in glibc and musl, linux aarch64, macos on Intel
  and Apple silicon, and windows x86_64. Each archive is attached to the release for its tag.
- Every target runs its own binary before packaging: `--version`, `init`, `status`. A build that
  compiles and cannot start is what that step catches, and the first Windows build needed a DLL beside
  the binary with no compiler error to say so.
- The publish job reads the asset list back from the API and fails when fewer than six arrived.

## [0.7.0] - 2026-11-20

### Added

- `gesta mount X:` presents a branch through WinFSP without a checkout. Read-only, because a write to a
  branch that is not checked out is a merge policy and not a filesystem call.
- The pack this server writes carries git deltas. On this project's history: 6633 to 1700 KiB, 6.65x
  git's pack to 1.70x, with git fsck clean and every object rebuilding byte for byte.
- Delta chains are capped at 50, which is git's own limit. A cap of 8 was tried and made the pack
  larger, because git's own pack of this history reaches 34 levels.
- The first build of this project on Windows. The Windows SDK and LLVM were missing, and Smart App
  Control blocked every cargo build script until it was turned off.
- `status` at 100000 files went from 388 to 274 ms across this release, and the comparison with git is
  now produced by one script that runs both tools rather than assembled from separate runs.

## [0.6.0] - 2026-11-18

### Added

- `gesta mount X:` presents a branch through WinFSP without a checkout. Read-only, because a write to
  a branch that is not checked out is a merge policy and not a filesystem call.
- The pack this server writes now carries git deltas. Measured on this project's history: 6633 to 1700
  KiB, from 6.65x git's pack to 1.70x, with `git fsck` clean and every object rebuilding byte for byte.
- Delta chains are capped at 50, which is git's own limit. A cap of 8 was tried first and made the pack
  larger, because git's own pack of this history reaches 34 levels deep.
- The first build of the project on Windows: the Windows SDK and LLVM were missing, and Smart App
  Control blocked every cargo build script until it was turned off.
- Every attempt now carries a cost: bytes read, turns, and cost per pass. A pass rate says the work
  can be done and says nothing about what it cost, and the published harness benchmark that held
  the model fixed found cost moving 17.5x across harnesses while quality stayed within 17 points.
- Setup and checks are not charged, because they are the harness's work rather than the tool's.
- Division is by passes, not attempts. A run with no passes reports the absence of a figure rather
  than zero, which would read as free.
- `review --json` used to print text: the flag was accepted and ignored. It carries the same answer
  as data now, with each step's risk band, score, reasons, files and stale references.
- `bench/harness/compare.py` prices gesta and git on the same six questions, in the form each tool
  has for that answer. Measured: gesta answers all six at 0.92x git's cost per answer.
- Eight tests require the cost model to separate a quiet tool from a chatty one, and to refuse a
  ratio against zero passes.
- Every task carries a reference answer, because a check that has never been passed cannot be told
  apart from a broken one.
- `--selftest` runs each setup with no work done and requires that not every check passes. It found
  three tasks that performed their own goal inside the check, and one that restored the state it
  started in and so could not tell work from no work.
- `--mutate` plants four kinds of defect across the task set, nineteen plantings in all, and
  requires that every one is caught by a task check or a criterion. It found four faults a passing
  run could not: a criterion reading a truncated tail it could never parse, a criterion judging a
  script's concatenated output as if it belonged to one command, and two plantings whose defect
  never reached the path they claimed to test.
- Attempts end as passed, failed, timed out, or broken, with the last two as separate outcomes. A
  run stopped by a clock says nothing about the work.
- Commands run in a scrubbed environment: an allowlist, an explicit list, and a secret-shaped name
  dropped even when listed. Credentials are on neither list.
- Every attempt is scored on the deliverable and separately on five obligations: quiet error stream
  on success, a refusal that explains itself, no database path or SQL error reaching the reader, no
  panic, and `--json` a parser can read.
- `pass@k` and `pass^k` are reported together, with bootstrap intervals, because capability with
  retries and reliability without them are different questions.
- The bootstrap resamples tasks and never runs. One task reports `[0, 100]` rather than certainty
  nobody earned.
- `--selftest` and `--mutate` are gate steps, so a passing score cannot be produced by an instrument
  that sees nothing.
- `tools/list` carries `ttlMs` and `cacheScope`. The catalog is 4,426 bytes, about 1,106 estimated
  tokens, and a client following the spec could not cache it, so it was paid on every model call.
- `server/discover` reports the protocol version, the server identity, and instructions that say
  which tool to read first and how it differs from its nearest neighbour.
- An argument error is `-32602` instead of `-32603`. A missing `path` is the caller's mistake, and a
  client that cannot tell that from a server fault either retries forever or reports a fault that
  does not exist.
- `bench/harness/mcp_eval.py` scores what calling a tool directly cannot: thirteen requests, each
  naming the tool that answers it and the arguments it implies, with selection, argument accuracy,
  per-tool precision and recall, and restraint scored apart. A request no tool answers must be
  declined, because a forced fit turns "I cannot" into an action.
- Every capped list names the command that lists everything: `diff --json` for skipped binaries,
  `review --json` for stale references, `remote inspect --json` for author strings.
- `grep --max-line` cuts a long line and states its real length. Cutting is opt-in, because a caller
  that receives a shortened line has no other place to fetch the original.
- A review that finds no stale reference reports how many files could hide one, and the count of
  places that build a name at run time or forward it through another name. Silence in that case
  made a clean result and a blind result look identical.
- `remote inspect` reports what a push would carry before it carries it: changesets, bytes, and
  every author string, with the ones naming a person counted apart. `--check-identity` makes that a
  refusal.
- `anonymise` replaces the author on changesets that already exist. A signature covers the author,
  so the rewrite drops it and says how many; a replacement that is itself an address is refused,
  because swapping one identity for another is not anonymising.
- `grep --history` searches every recorded version, `--regex` and `--word` search by shape.
- `brief` answers where a session stands in one call, and `brief --fix` does the safe half of what
  it reports.
- Subrepositories, with a path that points at another repository.
- A JSON schema version on every document, because a machine parses it and a person does not.
- Object storage over S3 with SigV4, needing no server, with credentials sealed and never in
  `argv` or a URL.
- A shallow clone takes only the newest changesets and can be extended later.
- `land` refuses when the target moved since it was read.
- Structured errors: ten codes, an exit status that carries the same distinction, and one JSON
  document per invocation.
- Git interoperability: import and export with matching commit ids, verified against real git.
- `gc`, and the true storage numbers in `docs/storage.md`.
- Packing small objects was measured, made things worse, and was removed. The numbers are recorded.
- Binary files are stored raw rather than refused.
- Non-ASCII paths no longer panic.
- `fsck --worktree` checks the disk as well as the database.
- `impact` finds callers a change breaks outside its own diff.
- A landing can be refused by a hook, with both branches left untouched.

### Fixed

- A push that deletes a branch deletes it. The empty-pack path answered `ok` for every command
  without doing anything, so git printed `- [deleted] throwaway` for a branch the server still had.
- `delete-refs` is advertised, a zero new id is a deletion, `old` is checked before anything is
  removed, a token scoped to other branches is refused, and the last branch cannot be deleted
  because a repository with no branch refuses every command that needs one.
- `tag` resolves its target before storing it. `tag v2 main` used to store the string `main`, and
  the tag existed, appeared in the list, and resolved to nothing.
- A tag may point at a branch, a changeset, or another tag, with a bounded walk so a cycle is
  reported rather than hanging. `tag --list` no longer demands a name it does not use.
- `blame --ignore-rev` names a revision whose lines should be attributed to the change before it,
  and `.gesta-blame-ignore-revs` at the repository root is read without being asked.
- A hook that changed after installation is refused rather than executed, and `hook status` shows
  both hashes. `pre-land` runs before a branch merges into a shared target, which is when a change
  stops being private and the last point where a failing suite costs one person instead of
  everybody.
- `review --from <branch>` uses the merge base rather than the other branch's head. Reviewing a
  feature against a main that had moved one commit used to list every changeset main already had.
- Three outcomes with three exit codes: passed, failed, and did not run. A skipped check was
  recorded as a pass, and a mistyped step name selected nothing and printed the same sentence a full
  pass prints. `osv` looked for its scanner at a one-off path and reported "did not run" on a
  machine that had it installed.
- A delta could not decode a line that was blank.
- Undo to an empty branch left every file on disk.
- Two paths differing only by a backslash collided on Unix.
- A three-way merge duplicated a line the other side had already written.
- A stash with a deletion reported there was nothing to save.
- An installer left a partial file behind when a download failed.
- A `winget` suggestion that changes nothing was replaced with the command that does.

## [0.5.0] - 2026-11-17

### Added

- Deltas are sent on the wire, so a bundle follows the size of the change rather than the size of
  the history.
- Sparse checkout limits the working tree to a set of paths, with the scope applied to both sides of
  the comparison so a file in the branch tree that was never written is not read as deleted.
- `branch conflicts` reports a conflict as data, per region, with both sides and context.
- TLS, behind a feature so a build without it stays small.
- An S3 remote that needs no server, with SigV4 signing.
- Remote credentials stored sealed, and a delta push no longer erases a bucket.
- A branch list read from a bucket, and the hosting comparison in `docs/hosting.md`.

### Changed

- `undo` is reversible and keeps the working tree honest.
- `land` uses a compare-and-swap, and the risk score learns from reverts.
- `review` shows a stack step by step with a reason for every risk point.
- `diff --from` and `diff --to` compare any two revisions.
- A pending snapshot that no longer matches the disk is reported.
- A name that is not found reports what does exist.
- The committed tree is read from a maintained table instead of rebuilt, so commit cost follows the
  size of the change rather than the size of the repository.
- The ignore check allocates nothing per pattern.

## [0.4.0] - 2026-11-17

### Added

- Access control for the HTTP remote: tokens, and an access log.
- MCP server over stdio, so an agent can act over the protocol.
- JSON output on every read command.
- A stat cache, and a git comparison.
- A release gate, which closed two dependency advisories on its first run.

## [0.3.1] - 2026-11-17

### Added

- An HTTP remote, so two machines can share a repository without a shared filesystem.

## [0.3.0] - 2026-11-17

### Added

- Three-way merge, undo, `fsck`, and bundles.
- Usable as primary source control for one developer.

## [0.2.0] - 2026-11-17

### Added

- First version. Source control for AI agents: changesets, branches, a working tree, and a store.
- Named ZenForge at this point. Renamed to gesta later in the same day, and the MCP tool prefix
  accepts the old name so a client configured before the rename keeps working.
