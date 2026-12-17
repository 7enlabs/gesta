# Operating gesta

P10 defines the operating model for the one-binary, one-process design. It is a written contract
plus the checks that make the contract true. Active-active writers are out of scope until the
single-host model is measured; this page does not pretend otherwise, and section 8 states the read
replica that is implemented beside it.

## 1. Boundary: one repository, one store, one process

A repository is the directory holding `.gesta/gesta.db` and the sidecar `.gesta/objects/` and
`.gesta/chunks/`. A process opens one repository at the root it was started in. There is no shared
object directory and no cross-repository lookup. The integration test
`a_backup_restores_on_a_fresh_host_and_a_second_repository_cannot_read_it` creates a second
repository and proves that a path committed in the first one is not readable there.

Two repositories can live on the same host, under different roots, with different tokens. That is
isolation by directory and by database file, not multi-tenancy inside one server. A server serves the
repository it was started in. If one process must serve several customers, run one process per
customer and put a reverse proxy in front.

## 2. Backup and restore drill

A backup is sealed. `gesta backup` requires `GESTA_BACKUP_PASSPHRASE`; an unsealed copy of the history
is a disclosure, not a backup. If the store is encrypted (`gesta store encrypt`), export
`GESTA_STORE_PASSPHRASE` for the backup, verify and restore commands as well.

```bash
export GESTA_BACKUP_PASSPHRASE='a long passphrase'
gesta backup /var/backups/acme-2026-12-07.backup
gesta verify-backup /var/backups/acme-2026-12-07.backup
```

`verify-backup` checks the sealed file without touching the live store. Run it after every backup and
before every restore.

A restore happens on a fresh host, into a fresh directory:

```bash
mkdir /srv/acme-restored
cd /srv/acme-restored
gesta init
GESTA_BACKUP_PASSPHRASE='a long passphrase' \
  gesta restore-repo /var/backups/acme-2026-12-07.backup --yes
gesta status
gesta mcp call gesta_read_file '{"path":"README.md"}'
```

The `--yes` is not a formality: it distinguishes recovering from a backup from replacing a store
because the wrong path was typed. The restore prints changeset, object, branch and tag counts; read
them back. A restore renames the previous store to `before-restore-<pid>-<nanos>` and leaves it in
place. If a restore dies part way, the next restore names the leftover rather than deleting it.

The drill is a test, not a paragraph:
`a_backup_restores_on_a_fresh_host_and_a_second_repository_cannot_read_it` creates a repository with
a committed file, seals a backup, initializes a fresh directory, restores, and reads the file back
through `gesta mcp call`. It then initializes a second repository and proves the same path is not
readable there.

## 3. Audit retention

The audit log is `.gesta/audit.log`, one JSON document per line. It records refusals as well as
successes: no token, expired token, wrong role, path refused, branch refused, bad request and failed
work.

The log rotates at 32 MiB and keeps one previous generation. Retention is a command, so a policy is
applied to the records rather than to a whole file:

```bash
gesta remote token audit --refused --limit 50
gesta remote token audit --prune-before 2026-09-01
```

`--prune-before` accepts a unix timestamp or an ISO date and deletes events older than that cutoff.
Unreadable lines are kept, because deleting a damaged line would hide the damage. Forward the log to
a collector with `.gesta/audit-url` and `.gesta/audit-token`; the local file is written first and
unconditionally, so a collector being down never costs the local record.

The test `retention_removes_old_audit_lines_and_keeps_damage_visible` writes one old, one new and one
damaged line, prunes before 2026-01-01, and asserts the old line is gone, the new line is present and
the damaged line is still visible.

## 4. Tokens: expiry, rotation and revocation

Tokens live in `.gesta/auth`, one per line, with fields for secret, role, name, path scope, expiry and
branch scope. The server re-reads the file on every request, so a rotation or removal takes effect
without a restart.

```bash
gesta remote token add write agent-a --scope 'src/**' --expires 2027-03-01
gesta remote token rotate agent-a
gesta remote token list
gesta remote token remove agent-a
```

`--expires` accepts a unix timestamp, an ISO date or `never`. A typo is refused: an unparseable value
must not silently create a permanent credential. An expired token is refused with 401 and recorded
with decision `expired`. `token list` shows the last time each name appeared in the audit log,
including refused requests, which is the row an operator uses to decide what to remove.

Rotation keeps the role, scope, expiry and branch pattern and changes only the secret. The old secret
stops working on the next request. A running server does not need a restart.

## 5. Health and metrics

`GET /v1/health` is open, so a monitor can tell the process is alive without a credential. It answers
the text `ok`.

`GET /v1/metrics` uses the same read token as the rest of `/v1/`. It returns one JSON document:

```json
{
  "branch": "main",
  "head": "cs...",
  "changesets": 42,
  "objects": 380,
  "audit_events": 120,
  "audit_refused": 7,
  "audit_last": "2026-12-07T09:00:00Z",
  "audit_decisions": {"allowed": 113, "no-token": 7}
}
```

There is no second metrics store. The counts come from the same SQLite database and audit file the
commands read, so a dashboard cannot drift from `gesta status` or `gesta remote token audit`.

## 6. Capacity, and what the numbers mean

- **128 concurrent connections.** Past the ceiling the server answers `503` with `Retry-After: 1`
  rather than letting a socket wait. Raise it with `GESTA_MAX_CONNECTIONS` and a measured memory
  budget: the body budget is 1 GiB in flight regardless, so more connections do not mean more memory.
  The variable is read once at startup, and `/v1/metrics` reports the ceiling in force.
  `/v1/metrics` reports `refused_over_ceiling` and `max_connections`, so the decision to raise it is
  made from a count rather than from a complaint: a server that refused four thousand requests and
  one that refused none otherwise look identical from outside.
- **Health is not readiness.** `/v1/health` answers `ok` without touching the store, which is what a
  liveness probe needs: a probe that failed while the repository was briefly locked would restart a
  working server. `/v1/ready` reads one row through a read-only connection and answers `503` when the
  store cannot answer. Point liveness at the first and traffic at the second.
- **Readers are parallel, writers are not.** SQLite WAL allows concurrent readers and serialises
  writers, so a read-heavy job can use every core: `open_db_read_only` gives each worker its own
  connection with `query_only` set. The export of a 100,000-file tree went from 4,414 ms to 3,787 ms
  when its body reads moved from one connection to one per worker, which is what made it level with
  git. Writing still serialises. Agents that
  write at once queue on the write lock; the measured 100-writer run takes about 1.2 s end to end.
  Split work with `--path`, a separate `worktree`, or separate branches when throughput matters.
- **A bundle is built once per branch, head, depth and `have` set.** The result is cached under
  `.gesta/bundles/`; a repeat request is a file read rather than a second compression pass. A
  concurrent request for the same key waits on that bundle's file lock and then reads the same bytes,
  so four cold clones cost one compression pass. Measured on a 3,000-file tree: first request 345 ms,
  repeat 4 ms, byte-identical; four concurrent cold requests 320 ms against 1,200 ms for four
  sequential builds.
- **One primary, any number of read replicas.** A replica runs `gesta serve --read-only` and answers
  reads only: every POST, including `git-receive-pack` over http or stdio, gets 403. A write accepted
  by a replica would diverge with no merge protocol behind it, so the refusal is in the route table.
  Replication stays explicit (`gesta remote replicate <remote> --branch <name>`); failover is
  promoting a replica after that command has caught up, not automatic leader election.
- **Bundles over 2 GiB on apply.** The HTTP clone path streams in 8 MiB parts, but applying a bundle
  is capped by the inflate guard (1 GiB per object, 2 GiB total). A repository past that needs
  `GESTA_MAX_INFLATED_BYTES` and `GESTA_MAX_INFLATED_TOTAL_BYTES` raised, plus the memory to match.

## 7. The dependency warning that was accepted, and is now gone

`cargo audit` used to report `paste` as unmaintained (`RUSTSEC-2024-0436`, no fixed upgrade). The gate
reads only vulnerabilities, so it was a warning rather than a failure, and this section existed so the
reason stayed written down instead of being silenced with an `ignore` nobody could explain later.

`paste` was never a dependency of gesta. `cargo tree -i paste --target all` put it under `winfsp`, a
`cfg(windows)` dependency: the driver `gesta mount` uses on Windows, with `paste` as the proc macro
behind its generated bindings and no feature to turn it off.

**An earlier version of this section said `winfsp` was a build dependency only, and it was wrong.**
Dropping it from `[target.'cfg(windows)'.build-dependencies]` - where it was borrowed for one
`cargo:rustc-link-arg` call - does not remove `paste`, because the runtime entry remains. Measured:
after inlining that build helper into `build.rs` and deleting the build dependency, `cargo tree -i
paste --target all` still printed `winfsp -> gesta`, and `cargo audit` still reported the warning. The
inlining was reverted: it would have moved a link flag into hand-written code that no non-Windows job
compiles, in exchange for a warning that did not go away. The lesson is the one that outlived the
warning: check the dependency graph, not the manifest section you are looking at.

**The fix arrived from upstream on 14/12/2026.** `SnowflakePowered/winfsp-rs#62` replaced the single
proc macro with `pastey`, the maintained fork, and merged as `4f204405`. The crate came out the same
day as `winfsp 0.13.3+winfsp-2.1`, which is a one-line dependency difference: `paste ^1` out,
`pastey ^0.2` in. Bumping the dependency is all gesta needed, and what the bump answered here:

```
cargo tree -i paste --target all    error: package ID specification `paste` did not match any packages
cargo tree -i pastey --target all   pastey v0.2.3 -> winfsp v0.13.3+winfsp-2.1 -> gesta
cargo audit                         192 crate dependencies, no warning printed, exit 0
```

The gate stopped needing the allowlist entry at the same moment: `ACCEPTED` in `bench/gate.py` is now
empty, and had the entry been left in it, the scan would have called it stale and failed the step. An
allowlist that is not trimmed when its reason disappears turns into a place where the next warning
hides.

What the bump does not prove is that the Windows mount still builds, because a Linux worker has no
MSVC headers: `cargo check --target x86_64-pc-windows-gnu` never reaches a line of gesta. The first
blocker is bindgen looking for `libclang` and finding none. Pointing it at the one this box has
(`LIBCLANG_PATH=/usr/lib/x86_64-linux-gnu`, clang 19) moves the failure one step: `winfsp-sys`
0.12.2's bindgen step then dies inside mingw's own gcc 14 headers, `ia32intrin.h` redefining
`__rdtsc` and `xmmintrin.h` converting `__m128` to `int`, and `build.rs` turns that into
`Unable to generate bindings`. That is clang failing to parse gcc's intrinsics headers for a mingw
target; nothing in that log is about gesta. The Windows job in CI is what builds that target, so a
dependency change that touches only `cfg(windows)` is merged on the strength of the Windows job, not
of a local build.

### The three that were yanked, and are not any more

`cargo audit` used to report **four** warnings: this one and `serde`, `serde_core`, `serde_derive`
1.0.229, each `yanked`. A yanked crate is one the publisher withdrew; the trustworthy version is the
one next to it. 1.0.228 was clean, 1.0.230 was newer still, so `cargo update -p serde --precise
1.0.230` both cleared the warning and moved forward:

```
4 allowed warnings found   ->   1 allowed warning found
```

That last one was `paste`, and it went to zero when the bump above landed, while these three had been
fixed two days earlier by a version pin.

`serde` was never declared in this `Cargo.toml` - it arrives through the dependencies - which is why
the yanked version survived until something looked at the audit output rather than the build result.

## 8. Failure model and what is not promised

- The process is the unit of failure. If it exits, clients retry; SQLite recovery applies.
- A backup is the unit of disaster recovery. Test the restore, not only the backup.
- A repository is the unit of isolation. There is no shared object namespace.
- Automatic leader election is not implemented. Two writable stores are supported by
  `remote replicate --bidirectional`: each side fetches, fast-forwards when behind, pushes when ahead,
  and reports a diverged pair without overwriting either head. A divergence still needs a person to
  merge one side; there is no last-writer-wins and no automatic conflict resolution.
- A **read replica** is implemented as a special case of the same command. `gesta remote replicate
  <remote> --branch main` follows a branch forever, bringing each new head into this store through
  the same path `gesta remote fetch` uses, and publishes it under the branch name the origin serves
  so a client can clone the replica with no `--branch`. Point the server at the replica and it
  answers reads from its own copy. Add `--bidirectional` to let both stores take writes and follow
  each other.

      # on the replica
      gesta remote add origin https://origin.example
      gesta remote replicate origin --branch main            # loop, 30s between rounds when idle
      gesta remote replicate origin --branch main --once     # or let a timer drive it
      gesta remote replicate origin --branch main --bidirectional --once  # two writable stores
      gesta serve --port 8080

  Measured by `bench/replicate.py` and `bench/active_active.py`: a plain `remote clone` of the
  replica works, follows a second origin commit, and a round with nothing new reports `unchanged`
  rather than a fresh head. In bidirectional mode a commit on either store reaches the other, a
  converged round says `unchanged`, and two commits made while isolated leave both heads intact with
  `diverged` reported on both sides.

## 9. Checklist for a new deployment

1. Create the repository and commit the first changeset.
2. Generate a read token and a write token, with expiry dates.
3. Set `GESTA_AUTH_KEY` so digests are keyed, not plain SHA-256.
4. Configure `.gesta/audit-url` if a collector exists.
5. Schedule `gesta backup` and `gesta verify-backup`.
6. Run the restore drill into a fresh directory and read a file back.
7. Point the liveness probe at `/v1/health` and the traffic probe at `/v1/ready`; point the
   dashboard at `/v1/metrics` with a read token.

## 10. Signing a release tag, once the key exists

`docs/releases.md` lists tag signing as open because it needs a key that represents this project.
This section is the procedure for the day that key exists, so the decision is the only thing left.

SSH signing rather than GPG: the same key GitHub already accepts for authentication can sign, and
`git verify-tag` needs no keyring daemon.

```bash
# once, on the machine that cuts releases
ssh-keygen -t ed25519 -C "release signing" -f ~/.ssh/gesta_release
git config --local gpg.format ssh
git config --local user.signingkey ~/.ssh/gesta_release.pub

# a file of who may sign, so verification is a decision and not a default
mkdir -p .git/allowed_signers
printf '%s %s\n' "7enlabs <7enlab@gmail.com>" "$(cat ~/.ssh/gesta_release.pub)" \
  > .git/allowed_signers/gesta
git config --local gpg.ssh.allowedSignersFile .git/allowed_signers/gesta
```

Then every tag is created with `-s`, and the check is part of the release, not an afterthought:

```bash
git tag -s v0.12.1 -m "gesta 0.12.1"
git tag -v v0.12.1                       # exits 0 only when the signature matches allowed signers
```

Two things this does not do. It does not make the signature mean anything to someone who has not seen
the public key, so publish it wherever the install instructions are. And it does not stop a tag being
deleted and recreated; that is the ruleset's job, and the ruleset needs an admin token.

The assertion a reader should make: `git tag -v` on the newest tag exits 0, and the key it names is
the one on the project page. Anything less is a signature that says a file was signed.
