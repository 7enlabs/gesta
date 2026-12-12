# Roadmap P4 to P10

P0 to P3 are closed. This page assigned the product gaps that remain to seven phases, ordered by what
blocks a team first, not by what is easiest to write. P4 to P10 landed on 07/12/2026. High availability is the one named limit, and it
needs a different storage model rather than another flag.

The evidence column names the measurement or the document that makes the gap real. A gap with no
number and no failing check is an opinion, and does not belong here.

| Phase | Gap | Evidence in this tree | Exit criterion |
|---|---|---|---|
| **P4 (landed)** | Cross-file storage duplicated content that several paths share | `find_delta_base` now chooses a whole object of similar size with a shared prefix, stores the target as one delta in its own row, and `gc` follows `base_id`. A 200-file shared-prologue fixture holds **200,192 bytes**, 199 deltas and one whole base; `fsck` reports 200 objects and 0 orphans. | The regression test `a_new_file_with_a_shared_prologue_is_stored_against_a_neighbour` passes, the unrelated shape stays whole, and `gc`/`fsck` pass. `docs/storage.md` records the measurement. |
| **P5 (done, with named limits)** | Git metadata fidelity stopped at line endings | Mode-only changes (`branch_tree_modes`), gitlinks (`ls`/`visible_at`) and `filter=lfs` are covered. The remaining cases are limits with a reason: a custom Ed25519 tag signature cannot be a git tag signature; Windows with `core.filemode=false` records `100644` as git does; diff/merge drivers and other filter programs are not executed because a cloned rule is attacker-controlled. | The unit tests `a_mode_only_change_is_recorded_and_reaches_the_tree`, the `ls` gitlink fixture and `filter_lfs_sends_the_path_to_the_sidecar` pass; `docs/git-parity.md` names every limit and why git differs. P6 is next. |
| **P6 (done)** | Sparse checkout and the mount were conflated | The mount is built by `TreeIndex::from_store` from `branch_tree`, not from the working tree, so it already shows every path on the branch. A sparse scope only controls what `checkout` writes. The regression test `the_mount_index_includes_a_path_the_sparse_checkout_leaves_out` commits `in/` and `out/`, narrows the scope to `in`, prunes `out/`, and still finds `out/hidden.txt` in the index. | The test passes and the mount still refuses writes; no network fetch is needed because the bytes the branch names are already in the store. If a blob is genuinely missing, `body_of` returns nothing and the mount reports not found. |
| **P7 (done)** | LFS was compatible at the pointer and lock layer, not at the client edge | A real git-lfs 3.4.1 clone/pull failed with `missing protocol` on a path-only href. The server now builds an absolute href from the Host header; the transfer stays `basic`, which is what the client negotiated. | Real 3 MB/4.5 MB clone, pull-write, push and second clone against `gesta serve`; the lock API stays 12/12. The exact commands and the `/repo.git` URL requirement are in `docs/lfs.md`. |
| **P8 (done)** | Interactive resolution was missing | `stash save --interactive` lists every hunk and asks `y/N/a/q`; `gesta resolve <source> --target <branch>` shows each conflict region's ours/theirs and asks `o/t`, then lands a merge changeset with two parents. | `tests/interactive_stash.rs` covers hunk choice and `tests/resolve_merge.rs` proves a `t` choice lands `feat` with parent2 set. |
| **P9 (done)** | The agent surface covered the daily verbs, not the product | MCP exposed 12 tools when P9 opened; it exposes 21 against 66 commands now. `docs/mcp-coverage.md` maps every top-level command to a tool or a written reason it stays CLI-only, and `bench/mcp_coverage.py --check` is a gate step. Hooks still receive git's argv, but now also get `GESTA_HOOK` and `GESTA_ARGS` so a hook can tell which system called it. | The coverage check passes for 66 commands (16 through MCP) and refuses a tool name no longer declared; `a_hook_can_tell_it_was_called_by_gesta_not_git` proves the environment half. |
| **P10 (done, with named limits)** | Operations are single-repository and single-process | The design is one binary, embedded SQLite and no daemon. `docs/operations.md` now covers the backup and restore drill, 32 MiB audit rotation plus `--prune-before`, per-repository isolation, token expiry with a typo-refusing `--expires`, rotation without restart, and `/v1/health` plus a read-token `/v1/metrics`. High availability and cross-host replication remain out of scope, by name. | `tests/operations.rs` restores a sealed backup into a fresh repository, reads the file back, then proves a second repository cannot read the first repository's path. It also proves retention removes old lines but keeps damaged ones, and that an unparseable expiry is refused. `metrics_names_the_branch_and_counts_the_store` checks the metrics document. |

## P4 (landed): the storage gap that was worth the schema work

The surviving storage gap is not "small files are slow". The current tree is **2.17x to 2.60x** git on
three 1,000-file shapes, after both stores compacted. The measured win was narrower: 200 files that
share a 200-line prologue store **168,836 bytes** as a delta chain against **1,591,464 bytes** whole, a
**9.43x** saving.

The implementation chooses a base only when it is a whole object of a similar size with a matching
64-byte prefix, keeps the new delta in the object's own row with a `base_id`, bounds the probe window
and the attempt count, and lets `gc` follow the base edge. The regression test covers the shared case
and the unrelated case. What remains is not a feature gap: a tree whose shared region starts past the
probe window is a worse delta anyway, and a body too small to pay for a pointer stays whole by design.

The failure mode from the earlier packing attempt remains the guard: a pointer into a shared segment
cost more than the seven-byte body it replaced. `docs/storage.md` records both numbers.

## P5 (done, with named limits): metadata is where "git compatible" stops

Line endings are the easy attribute. The hard cases are the ones a real repository contains:

- **filter** : `filter=lfs` maps to the sidecar/chunk destination; other filter programs are recorded
  as unknown and are not executed, because a cloned rule is attacker-controlled;
- **diff** and **merge** drivers are recorded as unknown and not executed for the same reason;
- **mode-only** changes are recorded: the branch keeps a `branch_tree_modes` row beside each tree
  entry, and the commit compares it with the scan;
- **Windows** has no executable bit to read; a file added there records `100644`, as git does with
  `core.filemode=false`, while an imported `100755` is preserved;
- **gitlink** paths are listed by `ls` through `subrepo::visible_at`, with the pinned changeset;
- **signed tags** stay a named limit: a custom Ed25519 signature cannot be a git tag signature, so
  `git tag -v` does not see it.

This phase is not "implement every git feature". It is "make every metadata claim in the docs true,
or move the claim to the limits page with the reason". The differential tests are the product.

## P6 (done): sparse checkout and the mount were different questions

The mount was already a read-only view of `branch_tree`, not of the working tree. A sparse scope
narrows what `checkout` writes; it never removed the branch entry or its object. The old roadmap
described a fetch-on-read feature, but there was nothing to fetch: the bytes named by the branch were
already in the store. `the_mount_index_includes_a_path_the_sparse_checkout_leaves_out` is the
regression: it commits `in/` and `out/`, narrows the scope to `in`, prunes `out/`, and the index still
finds `out/hidden.txt`.

What remains a real limit is the working tree, not the mount: a sparse checkout leaves a path absent
rather than fetching it when a tool opens it. That is a different feature, and it is stated in
`docs/limits.md` as such.

## P7 (done): LFS at the client edge

The pointer, the sidecar and the lock API were present, but the batch href was a path. A real
git-lfs 3.4.1 client rejected it with `missing protocol`; the server now builds an absolute href from
the request's Host header. Measured against a live server: clone, `lfs pull`, a 4.5 MB `lfs push`, and
a second clone all succeed byte for byte, with the transfer adapter the client negotiated (`basic`).
The `/repo.git` suffix is required in the clone URL because git-lfs appends `.git` to a remote with no
path; `docs/lfs.md` records that and the TLS scheme caveat.

## P8 (done): the person at the terminal

`stash save --interactive` gives a person the hunk picker an agent already had. `gesta resolve <source>
--target <branch>` shows each conflict region's ours and theirs, asks `o` or `t`, and lands the merge
changeset with both parents, so a terminal path no longer requires editing markers by hand. A partial
line is still not pickable; a hunk is the finest grain.

## P9 (done): close the agent gap

The MCP surface was built for the daily loop; quoting a tool count alone hid which commands a caller
could not reach. `docs/mcp-coverage.md` is now the table: every top-level command has either a tool
name or a reason it stays CLI-only, and `bench/mcp_coverage.py --check` runs as a gate step. Sixteen of
66 commands travel through MCP; the rest are operator actions, long-running servers or reports whose
shell form is simpler than a tool schema. Hooks keep git's argv, but `GESTA_HOOK` and `GESTA_ARGS` let
a hook tell which system called it without guessing.

## P10 (done, with named limits): the operating model

"One binary, no daemon" is a design constraint, not an excuse to leave operations undefined.
`docs/operations.md` writes the model down and the checks make it true: a sealed backup restores into
a fresh host and a fresh repository reads the file back; a second repository cannot read the first
one's path; `--prune-before` removes old audit lines and keeps damaged ones; `--expires` refuses a
typo instead of creating a permanent token; `/v1/metrics` reports from the same store the commands
read. High availability is out of scope until the single-host model is measured, and that is stated
rather than implied. Read replication is implemented and measured (`gesta remote replicate`, below);
only the writer side is open.

## P10.1 to P10.5 (done): what the operating model could not see

P10 wrote the model down and tested restore and isolation. Measured afterwards, five things it
described were either not observable or not level with git, and a description nobody can check is the
part of an operating model that fails first.

**P10.1 - the export is level with git.** Writing packfiles instead of 100,102 loose objects took the
100,000-file export from 5,980 ms to 4,414 ms; reading the object bodies on the worker threads, each
with its own read-only SQLite connection, took it to **3,787-3,820 ms** against git's 3,562-3,684 ms on
the same tree. That is **1.05x**, which is level in practice and still not faster, and both the table
and the page say 1.05x rather than "faster". The 4,423 ms on four cores against 4,780 ms on one was
what named the body read as the remaining cost: compression was not the bottleneck, and a change that
only added cores would have measured almost nothing.

**P10.2 - readiness is a route of its own.** `/v1/health` returned a constant, which is right for
liveness: a probe that fails while the repository is briefly locked would restart a working server, and
`health_needs_no_repository` pins that. What was missing was the other question. `/v1/ready` reads one
row through a read-only connection and answers `503` when the store cannot answer, so a load balancer
can tell "up" from "able to serve". `readiness_reports_a_store_that_cannot_be_read` removes the
database under a live directory and checks the two answers differ.

**P10.3 - the capacity ceiling is observable.** 128 connections with `503` and `Retry-After` is a
refusal a client sees once and a human never sees. `/v1/metrics` now reports `refused_over_ceiling`
and `max_connections`, so raising the ceiling can be argued from a number instead of from a complaint.

**P10.4 - a dead token names itself.** `remote token list` did not print the expiry field, so a token
that had stopped working looked identical to one that was misconfigured. It prints `never expires`,
`expires <date>` or **`EXPIRED <date>`**, and an unparseable field is reported as
`unreadable (...), treated as never` rather than echoed, because that is what the server will do.

**P10.5 - the page and the numbers are checked against each other.** `bench/thresholds_doc.py` fails
the gate when `docs/thresholds.md` and `bench/thresholds.py` disagree about which rows are over budget;
`bench/mcp_coverage.py --check` does the same for the command table. Both are gate steps, not habits.

## P11 (done): the gaps the outside review named, closed where code can close them

An external read of this repository on 08/12 named four weaknesses that were real rather than
cosmetic. Each one is now either fixed or written down with the number that bounds it.

- **The MCP surface stopped at the daily loop.** 11 of 66 commands had a tool. Branch create, switch
  and list, stash save, list and pop, undo, redo and the operation log now have tools, so a caller can
  do the whole session through MCP. 22 tools, catalog 9,173 bytes against the 256 KiB cap, and
  `docs/mcp-coverage.md` reports 16 commands reached.
- **The full-bundle route rebuilt the bundle on every request.** The streaming route already kept one
  built bundle under `.gesta/bundles` keyed by branch, head, depth and `have`; the JSON route ignored
  it. Measured on a 3,000-file tree: first request 345 ms, repeat 4 ms, byte-identical, 86x. The
  regression test is `a_second_bundle_request_is_served_from_the_file_the_first_one_built`.
- **Two documents disagreed with the table.** `docs/storage.md` still said there was no cross-file
  delta after P4 landed, and the thresholds table and page disagreed about `status.100k`. Both are
  now one number in one place, and `bench/thresholds_doc.py` fails the gate when they drift again.
- **Capacity was undefined.** `docs/operations.md` now names the 128-connection ceiling, the single
  writer, the bundle cache and the 2 GiB bundle-apply cap, with the measured numbers beside each.

What stays open, by name: active-active **writers** are deliberately not supported. Two hosts accepting
writes into their own SQLite files need a conflict protocol to decide whose history wins, and that
protocol is a different storage model; the stable topology is one primary and any number of read
replicas (`gesta serve --read-only`), with failover by promoting a replica after `remote replicate`
catches up. The SQLite single-writer is the design, not a bug, and parallel agents split by `--path`,
`worktree` or branch; a repository past 2 GiB of inflated bundle needs `GESTA_MAX_INFLATED_BYTES`
raised.

Cross-host **read** replication is not open. `gesta remote replicate <remote> --branch <name>` follows
a branch and publishes it under the origin's name, so a client clones the replica with no `--branch`;
`bench/replicate.py` drives the chain and `docs/operations.md` states what it does and does not
promise. The writer side is the part that needs the different model, and it is the part still out.

## What this order deliberately leaves out

- **Forge features.** `forge pull` reads from a forge, `forge push --all` sends several refs, and
  PR/MR, CI and protection reads are live-tested. A forge fetcher is not a P4 to P10 gap.
- **Token revocation.** `remote token remove` and `rotate` are honoured on the next request without a
  restart; the old sentence in `README.md` that says otherwise is documentation drift, not a gap.
- **Rebase, cherry-pick, bisect, hooks, submodules, LFS routes and notes.** They exist. The remaining
  work is fidelity and edge behaviour, which is why P5 and P7 are about conformance rather than the
  feature names.
- **More speed on `status`.** The 100,000-file run measured **200.5 ms** against a **150 ms** budget on
  12/12, with `git status` at 69.6 ms (**2.88x**), so it is over budget rather than at it. A phase that
  only shaves a few milliseconds would hide the storage and compatibility work that changes what a team
  can do.

## Sources

- `docs/storage.md`: tiny-file ratios, the failed packing attempt, and the 9.43x delta measurement.
- `docs/git-parity.md`: attribute coverage, modes, submodules, hunk picker and forge direction.
- `docs/limits.md`: sparse checkout, signed tags and the 512 MB HTTP body distinction.
- `docs/lfs.md`, `docs/upgrade-plan.md`, `README.md`: LFS routes, mount status and the closed phases.
- `bench/delta_share.py`, `bench/parity.py`, `bench/submodule.py`, `bench/sparse.py`, `bench/lfs_locks.py`: the
  checks that a phase must extend rather than replace.
