# Roadmap P4 to P10

P0 to P3 are closed. This page assigned the product gaps that remain to seven phases, ordered by what
blocks a team first, not by what is easiest to write. P4 landed on 07/12/2026; P5 is the next one, and
P6 to P10 are candidates until they are started.

The evidence column names the measurement or the document that makes the gap real. A gap with no
number and no failing check is an opinion, and does not belong here.

| Phase | Gap | Evidence in this tree | Exit criterion |
|---|---|---|---|
| **P4 (landed)** | Cross-file storage duplicated content that several paths share | `find_delta_base` now chooses a whole object of similar size with a shared prefix, stores the target as one delta in its own row, and `gc` follows `base_id`. A 200-file shared-prologue fixture holds **200,192 bytes**, 199 deltas and one whole base; `fsck` reports 200 objects and 0 orphans. | The regression test `a_new_file_with_a_shared_prologue_is_stored_against_a_neighbour` passes, the unrelated shape stays whole, and `gc`/`fsck` pass. `docs/storage.md` records the measurement. |
| **P5 (partial)** | Git metadata fidelity stops at line endings | Mode-only changes, gitlinks and `filter=lfs` are covered: `branch_tree_modes` feeds the commit comparison, `ls` lists a submodule with its pin, and `filter=lfs` routes a path to the sidecar. Still open: other filter programs, diff/merge drivers, a file added on Windows records `100644`, and a signed tag's signature does not travel through `git export`. | A differential suite against a real git binary covers line endings, `filter=lfs` (done), a mode-only change (done), a Windows-added executable, a submodule path in `ls` (done), and an exported signed tag. Each case either matches git or the limits page says why it cannot. |
| **P6** | Sparse checkout is a pattern filter, not a virtual working tree | `docs/upgrade-plan.md` and `docs/limits.md`: a path outside the sparse scope is absent; nothing fetches it on demand. The mount is read-only and exists on Windows, Linux and macOS, but a read outside the materialised set does not pull the object. | `gesta mount` serves a path outside the sparse pattern by fetching and materialising that object on first read; a test reads a file outside the set, compares bytes, and proves no write reaches the store. The three OS jobs stay green. |
| **P7** | LFS is compatible at the pointer and lock layer, not at every client edge | `docs/lfs.md` and `README`: batch API, object route and lock list/create/release pass; the transfer adapter is only `basic`; a signed tag's signature stays in the gesta store. | A real `git-lfs` client completes clone, pull and push against `gesta serve` using the basic adapter; a lock is acquired and released across two clients; a 600 MB object transfers without loading the whole body into memory. |
| **P8** | Interactive resolution is missing | `docs/git-parity.md`: `stash save --hunk` takes a hunk by number, but there is no interactive picker and no way to take part of a line; conflict output is structured for an agent, but a person still edits files by hand. | `gesta stash save --interactive` and a conflict resolver accept hunk choices from a terminal, show the three-way result, and write a merge changeset; the JSON form exposes the same choices to an agent. |
| **P9** | The agent surface covers the daily verbs, not the product | `README`: MCP exposes 12 tools; the CLI has 65 subcommands. Hooks exist but keep git's argument shape; there is no event subscription or long-running session protocol beyond MCP stdio. | A coverage table maps every command a caller needs for status, changeset, commit, branch, merge, diff, blame, tag, notes, undo, bisect and remote to an MCP tool or a documented reason it is CLI-only; `bench/mcp_json.py` and a new coverage check pass. |
| **P10** | Operations are single-repository and single-process | The design is one binary, embedded SQLite and no daemon. Tokens have roles and path/branch scopes, audit lines are written and can be forwarded, but there is no multi-tenant isolation, retention policy, metrics endpoint or high-availability story. | A written operating model covers backup and restore drill, audit retention, per-repository isolation, token expiry and rotation, and a health/metrics surface. A test proves a restore into a fresh host and a second repository cannot read the first repository's objects. |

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

## P5 (partial): metadata is where "git compatible" stops

Line endings are the easy attribute. The hard cases are the ones a real repository contains:

- **filter** changes bytes on checkout or add; a filter can run an external program, so the design
  has to decide whether this tool executes it or refuses it with a named error;
- **diff** and **merge** drivers change what a person sees and how a conflict is resolved;
- **mode-only** changes are recorded: the branch keeps a `branch_tree_modes` row beside each tree
  entry, and the commit compares it with the scan;
- **Windows** has no executable bit to read, so a file added there records `100644`;
- **gitlink** paths are records, not tree entries, so `ls` cannot show a submodule where git would;
- **signed tags** are verified in gesta and exported as lightweight refs, so `git tag -v` knows
  nothing about the signature.

This phase is not "implement every git feature". It is "make every metadata claim in the docs true,
or move the claim to the limits page with the reason". The differential tests are the product.

## P6: sparse checkout and the virtual tree

The mount is already read-only and byte-identical on the three operating systems. The gap is what
happens when a reader asks for a path the sparse pattern excluded. Today the answer is "absent". The
useful answer is "fetch it, then show it", with a cache and an eviction rule. That turns the mount into
a partial clone rather than a filtered checkout.

The hard part is not the read; it is the write refusal staying honest, the cache not hiding a deleted
object, and a network failure surfacing as a retryable error rather than an empty file.

## P7: LFS at the client edge

The pointer, the sidecar and the lock API are present. The remaining risk is compatibility: a real
`git-lfs` client chooses a transfer adapter from the batch response, and a client that expects
multipart or a different auth challenge must fail with a named error, not a hang. This phase is a
conformance phase, measured with the client a user actually installs.

## P8: the person at the terminal

Agents already receive structured conflicts. A person still edits markers by hand. The smallest useful
step is a hunk picker for stash and conflict resolution, with the same decision exposed as JSON so the
terminal and the agent do not grow two different conflict models.

## P9: close the agent gap

The MCP surface was built for the daily loop. A caller that needs tag signing, notes, undo, bisect,
worktree or remote administration still shells out. The coverage table is the deliverable; it makes
the missing tools a list rather than a surprise. Hooks should also accept this tool's argument shape
alongside git's, so a hook is not forced to guess which system called it.

## P10: the operating model

"One binary, no daemon" is a design constraint, not an excuse to leave operations undefined. This
phase writes the model down and builds the checks that make it true: restore drill, audit retention,
per-repository isolation, token expiry and rotation, and health/metrics. High availability is out of
scope until the single-host model is measured and documented.

## What this order deliberately leaves out

- **Forge features.** `forge pull` reads from a forge, `forge push --all` sends several refs, and
  PR/MR, CI and protection reads are live-tested. A forge fetcher is not a P4 to P10 gap.
- **Token revocation.** `remote token remove` and `rotate` are honoured on the next request without a
  restart; the old sentence in `README.md` that says otherwise is documentation drift, not a gap.
- **Rebase, cherry-pick, bisect, hooks, submodules, LFS routes and notes.** They exist. The remaining
  work is fidelity and edge behaviour, which is why P5 and P7 are about conformance rather than the
  feature names.
- **More speed on `status`.** The 100,000-file run is at the 150 ms budget. A phase that only shaves
  a few milliseconds would hide the storage and compatibility work that changes what a team can do.

## Sources

- `docs/storage.md`: tiny-file ratios, the failed packing attempt, and the 9.43x delta measurement.
- `docs/git-parity.md`: attribute coverage, modes, submodules, hunk picker and forge direction.
- `docs/limits.md`: sparse checkout, signed tags and the 512 MB HTTP body distinction.
- `docs/lfs.md`, `docs/upgrade-plan.md`, `README.md`: LFS routes, mount status and the closed phases.
- `bench/delta_share.py`, `bench/parity.py`, `bench/submodule.py`, `bench/sparse.py`, `bench/lfs_locks.py`: the
  checks that a phase must extend rather than replace.
