# Working in this repository

Read this file once. It names the check that enforces each rule, or the page that explains why the
rule exists. Load one reference when a task needs it; do not read `docs/` front to back.

## Build, test, gate

Start from current `origin/main`, not a stale clone: `git fetch origin`, then branch from
`origin/main`.

```bash
cargo build --release
cargo test --release
cargo fmt --all -- --check
python3 bench/gate.py            # every step; `python3 bench/gate.py git-push` runs one
```

The gate runs clippy twice: `cargo clippy --release --all-targets` must report zero warnings, and
`cargo clippy --release --bins -- -D warnings -W clippy::unwrap_used` guards the shipped binary.
Do not add `-D warnings` to `--all-targets`: test code carries thousands of intentional unwraps.

Gate exit codes are not two-way: `0` pass, `1` fail, `2` a step name that does not exist, `3` the
steps that ran passed and at least one did not run. **A `3` is not a pass.**

## Commits

- Author and committer are the maintainer, `7enlabs <7enlab@gmail.com>`. Do not pass
  `-c user.name/-c user.email`: that is how an agent identity reached a public commit once.
- A squash merge through the GitHub API rewrites the author to the token's account (`zencli`), so
  attribution survives only a local merge. That is an external limit, not a rule you can fix.
- One change per commit, and stage paths: `git add src/store/tree.rs src/store/tests.rs`. `git add
  -A` has put a helper script into a commit here twice; a dot-prefixed Python file at the root is a
  script written in a hurry, never source.
- Commits and tags are signed: `commit.gpgsign` and `tag.gpgsign` are on, `gpg.format=ssh`, and the key
  is the ED25519 signing key registered on the `7enlab` account (`SHA256:HExRUM8G...`). GitHub shows
  `verified: true` for both. A commit that shows up unverified was made on a machine without the key,
  which is a question to answer, not a formatting detail.

## What a change needs

- **A check that fails without it.** For anything a user or a client observes, prove it on the real
  artifact: a real `git clone`, a real push, not a re-read of our own response.
- **A measurement when the change is about cost**, on both sides at their best. Budgets live in
  `bench/thresholds.py`; a budget is raised only by a measurement showing the old one was wrong.
- **English** for code, comments, commits, issues and documentation.
- **No plans, roadmaps or studies in the tree.** The issue tracker is where work in progress lives;
  `python3 bench/docs_policy.py` refuses a tracked plan, an unchecked checkbox, a doc the router does
  not link, and a page over 32 KB.
- **No per-change summary in the docs.** The commit message and the PR body are the record; a doc
  that restates a feature is deleted by the same policy the next time someone touches it.

## Reference map

Load a page when its trigger fires, not before. `bench/docs_policy.py` fails if a page here is not
linked, so a new page is added to this table in the same commit.

| Trigger | Page |
|---|---|
| "What does it deliberately not do, and what does it cost?" | `docs/limits.md` |
| "Why is it shaped this way?" (a decision, a trap already paid for) | `docs/decisions.md` |
| Backup, restore, retention, health and metrics on one host | `docs/operations.md`, `docs/backup.md` |
| Remote backup to a bucket, and what it leaves behind | `docs/backup-remote.md` |
| Tokens, roles, scopes, the sealed store, what must never reach a commit | `docs/credentials.md`, `docs/secrets.md` |
| Hosting a server, an S3/R2 remote, TLS and pins | `docs/hosting.md`, `docs/s3-decision.md` |
| Git LFS: pointers, batch API, locks, the `/repo.git` URL rule | `docs/lfs.md` |
| Forge push, pull, pull requests, and what a forge does not give you | `docs/forge.md` |
| The command surface and which handler file each command lives in (generated) | `docs/commands.md` |
| Which command has an MCP tool, and the reason for each that does not (generated) | `docs/mcp-coverage.md` |
| Which budget is over, with the number behind it (checked) | `docs/thresholds.md` |
| What each bench proves (generated from `bench/` docstrings) | `docs/bench-index.md` |
| Installing a released binary, and what the installer verifies | `docs/install.md` |
| Cutting a release: version, assets, checksums, attestation | `docs/releases.md` |
| Moving a repository from git, and what changes in the workflow | `docs/migrating-from-git.md` |
| Concurrency: what one process guarantees, what a second writer may do | `docs/concurrency.md` |
| Landing a series: the queue, a moved target, a refused conflict | `docs/queue.md` |
| The JSON contract and its `schema` field | `docs/json-contract.md` |
| Revsets: syntax, precedence, what a prefix means | `docs/revsets.md` |
| Store layout, object identity, what a row costs | `docs/store.md`, `docs/objects.md`, `docs/model.md` |
| Where a change came from: provenance and attestation of history | `docs/provenance.md` |
| The automated reviewer's configuration and what it may comment on | `docs/pr-agent.md` |
| Who must approve a landing, and which paths need an owner | `docs/policy.md` |

## Traps that cost a day

- **A chunked request body carries bytes that arrived with the headers.** `read_chunked_body` takes
  any `Read`; the buffered path chains the header remainder in front of the socket. Building the
  reader on the socket alone made every push over 1 MB answer 400 (#789).
- **Bytes read with a header belong to whatever follows it.** The same shape appears in stdio and
  streamed upload paths; search for the chain before writing a second reader.
- **`git add -A`** puts helper scripts into commits, which then disappear from `git status`.
- **A squash merge rewrites the author** (see Commits above).
- **Verify a push by hash, not exit code**: `git rev-parse HEAD` == `git ls-remote origin
  refs/heads/<branch>`.
- **Do not edit the tree while the gate is running**, and do not run a second gate: it exits `2`
  with `another gate is running` and checks nothing.
