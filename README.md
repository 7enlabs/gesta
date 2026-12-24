# gesta

<img src="assets/gesta.svg" alt="gesta" width="112" align="right">

[![repo](https://img.shields.io/badge/github-7enlabs%2Fgesta-181717?logo=github)](https://github.com/7enlabs/gesta)

Source control for AI agents. Changesets live in SQLite, objects are content addressed and compressed, blame and history are derived on commit. One Rust binary, no daemon.

## Why

Git assumes a human working copy. You clone everything, stage, commit, push. An agent reads one file, writes one file, and does that thousands of times a day, so a full clone is wasted work and a full round trip per edit is wasted time.

gesta keeps the repository server side and answers questions about it directly. An agent can commit without ever holding the whole tree.

## Install

One command. It downloads a prebuilt binary where one exists for this machine and builds from
source otherwise, then prints the next steps ([docs/install.md](docs/install.md)).

Both installers check what they downloaded against the release's `SHA256SUMS.txt` before unpacking it,
and stop on a mismatch instead of falling back to a source build. A release that predates the
checksum file says so once and continues, because there is nothing to compare.

To verify by hand, or to check an archive before running any script:

```sh
BASE=https://github.com/7enlabs/gesta/releases/download/v0.12.0
curl -fsSLO "$BASE/SHA256SUMS.txt"
curl -fsSLO "$BASE/gesta-0.12.0-x86_64-unknown-linux-gnu.tar.gz"
sha256sum --ignore-missing -c SHA256SUMS.txt      # prints OK, or FAILED and exits 1
```

`--ignore-missing` is there because the file lists every target and a machine downloads one. If you
have the GitHub CLI, `gh attestation verify gesta-0.12.0-x86_64-unknown-linux-gnu.tar.gz --repo
7enlabs/gesta` answers a different question: not "is this the file the release published" but "did
this workflow build it from this commit".

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/7enlabs/gesta/main/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/7enlabs/gesta/main/install.ps1 | iex
```

A machine with no Rust still installs, because a prebuilt archive is tried first: the installer asks
GitHub for the newest release tag, builds the asset name the release actually carries
(`gesta-<version>-<platform>.tar.gz`), unpacks it and installs the binary. Without a release, it builds
from source and says how to get Rust in one command.

Two runtime facts are read from the published archives, not assumed. The Windows `.exe` links the
static CRT, so its import table names only system DLLs: no `VCRUNTIME140.dll` and no
`api-ms-win-crt-*` stubs, and a machine without the Visual C++ redistributable starts it anyway.
WinFsp is still needed to mount, and it is delay-loaded, so a missing install fails at `mount`, not
at startup. The macOS binaries are built but not notarized,
so a downloaded one needs `xattr -d com.apple.quarantine gesta` once. Their minimum systems differ
because `rustc` defaults differ: the x86_64 binary declares 10.12, the arm64 one 11.0.

From source, without the installer:

```sh
cargo install --git https://github.com/7enlabs/gesta.git
# or, in a checkout: cargo build --release
```

Dependencies: rusqlite (bundled SQLite), clap, sha2, hex, flate2, rustls, ring. No runtime, no
service, no daemon.

## Quick start

```bash
cd my-project
gesta init
gesta changeset create "Add feature" --author agent
gesta changeset commit cs1a2b3c4
gesta log
gesta blame src/main.rs
```

## Commands

| Command | Description |
|---|---|
| `init [--bare]` | Create `.gesta/` with the SQLite database |
| `status` | Branch, HEAD, pending changesets, added/modified/deleted files |
| `diff [--changeset <id>] [--name-only]` | Working tree diff, or one changeset's diff |
| `log [--limit N] [--oneline]` | Changesets, newest first |
| `changeset create <msg> --author <a> [--session S] [--intent I] [--path P] [--hunk P:N]` | Snapshot the tree, or only the named paths or hunks of them, recording which session made the change and why |
| `changeset commit <id>` | Commit one changeset, move the branch head |
| `changeset commit-all` | Commit every pending changeset in order |
| `changeset apply <id>` | Commit this and all earlier pending changesets |
| `changeset diff <id>` | Line diff for one changeset |
| `changeset list` | Pending changesets |
| `blame <file>` | Which changeset introduced each line |
| `history <file>` | Version chain with hash, time, author |
| `show [<rev>:]<file>` | File content at a changeset or branch |
| `ls [<rev>] [--path P] [--long] [--json]` | Every path the revision holds |
| `checkout <file \| .> [--changeset <id>]` | Materialise files from history |
| `restore <file \| .>` | Discard uncommitted changes |
| `sub add <path> <remote>` | Record a path as a subrepository |
| `sub list [--json]` | Pointers, what each is pinned to, and whether the checkout is present |
| `sub pin <path>` | Pin the child at its current head |
| `sub remove <path>` | Stop tracking the path as a subrepository |
| `stash save [--message M]` | Save the working tree aside and reset to the head |
| `stash list` | Saved stashes, newest first |
| `stash pop [--id N]` | Write a stash back, refusing over local changes |
| `stash drop [--id N]` | Delete a stash without applying it |
| `git import <path>` | Read a git repository into this one, no git binary needed |
| `git export <path>` | Write a repository Git reads; unchanged Git object graphs can keep commit ids, native Gesta changeset ids remain separate |
| `git push <remote>` | Send branches to any git remote through the git binary |
| `git pull <remote> [--pulls N]` | Fetch branches and, with `--pulls N`, the newest N pull heads |
| `forge pull <url> [branch]` | Fetch a branch and its tags from a git host, without the git binary |
| `gc` | Remove unreachable objects and vacuum the database |
| `brief [--json] [--fix] [--stash]` | Where the session stands, and `--fix` does the safe part |
| `grep <text> [--history] [--regex]` | Find text in the working tree, or in every recorded version |
| `hook list` | Which hooks are installed |
| `hook install <name> [--file F]` | Write a hook, reading stdin when no file is given |
| `stash save [--path P] [--hunk P:N]` | Set the working tree aside, or only the named paths or hunks |
| `hook remove <name>` | Remove a hook |
| `hook status [--json]` | Whether each hook still matches what was installed |
| `tag <name> [--changeset R]`, `tag --list` | Tag a branch, changeset or another tag |
| `remote inspect [--check-identity]` | What a push would carry, without carrying it |
| `anonymise [--author A] [--to S] [--dry-run]` | Replace the author on existing changesets |
| `blame <file> [--ignore-rev R]` | Which changeset introduced each line, past the revisions you name |
| `rebase <onto> [--branch B]` | Replay a branch's changesets onto another point |
| `rebase --continue` | Finish a stopped rebase using what is on disk |
| `rebase --abort` | Put the branch back where the rebase started |
| `diff --from A --to B` | Compare two revisions, for reviewing a step |
| `review [--from A] [--min-risk B]` | Read a stack step by step, with a risk read on each |
| `land <branch> --onto main --expect H` | Merge only if the target still has head H |
| `cherry-pick <id> [--onto B]` | Apply one changeset's change onto a branch |
| `bisect start <good> <bad>` | Begin a search for the changeset that introduced a fault |
| `bisect good \| bad` | Answer about the changeset under test |
| `bisect run <command>` | Drive the whole search from one command; exit 0 good, else bad, 125 skip |
| `hook install <name>` | Install a hook program; reads the body from stdin |
| `hook list` / `hook status` | Which points are installed, and whether a body changed since |
| `notes add <cs> -m <text>` | Attach a note to a changeset without changing it |
| `notes show <cs>` | The note a changeset carries |
| `notes remove <cs>` | Drop the note, leaving the changeset alone |
| `worktree add <path> <branch>` | A second working tree sharing this store |
| `worktree list` | The trees of this repository, the one holding the store first |
| `worktree remove <path>` | Remove a tree, leaving its store and branch alone |
| `bisect status` | Remaining candidates and questions asked |
| `bisect cancel` | Abandon the search and restore the working tree |
| `undo` | Undo the last operation |
| `ops [--limit N]` | Operation log |
| `tag <name> [--list]` | Named pointer to a changeset |
| `branch create/list/switch/delete/merge/info` | Branch operations |
| `remote add/list/push/pull/clone` | Remote sync over a path, `http://`, `https://` or `s3://` |
| `remote clone --depth N` | Take only the newest N changesets, then restore the full working tree |
| `remote deepen --depth N \| --unshallow` | Take more history, or all of it, without moving the head |
| `remote ls` | List the branches a bucket holds |
| `remote token add <role> <name> [--hashed]` | Generate an access token for serving |
| `remote token list` | Show configured tokens, last four characters only |
| `serve [--bind ADDR] [--port N] [--tls <cert\|self-signed>] [--key K]` | Serve this repository over HTTP or HTTPS |
| `mcp` | MCP server on stdio, exposing the repository as tools |
| `branch conflicts <source>` | Report merge conflicts as JSON without touching anything |
| `sparse set/list/clear` | Limit the working tree to a set of paths |
| `fsck [--prune] [--worktree]` | Verify integrity, optionally drop orphan objects; `--worktree` also compares the files on disk with the head |
| `stats` | Object counts and compression ratio |
| `ignore add/list/remove` | Ignore patterns |

### A versioned contract

Every JSON document carries `"schema": "gesta@1"`, and so does every MCP tool result. A parser
that meets a version it does not know should refuse it rather than guess at field names
([docs/json-contract.md](docs/json-contract.md)).

`log --json` and `changeset list --json` stay bare arrays, because a list cannot carry a key and
wrapping it would break the pipes people write. `--envelope` asks for the versioned object.

### Starting a session

```sh
$ gesta brief
branch:   main
head:     cs6455603ddbe5
next:     commit-work
changed:  1 file(s) differ from the head

the working tree differs from the head: `gesta changeset create` then `gesta changeset commit`, or `gesta stash save` to set it aside
```

`next` is one of `ready`, `commit-work`, `commit-pending` or `finish-rebase`, and the advice is
the command for that state. A stopped rebase outranks everything else, because nothing else is
safe until it is finished.

Answering this with separate commands costs four round trips and four blocks of output to keep
in context. One object is what an agent can branch on.

`--fix` acts on the two states that need no judgement: a snapshot that matches the disk is
committed, and one the disk has moved past is dropped rather than committed. Anything else is
refused with the reason and the command, because those choices lose data when guessed.

```sh
$ gesta brief --fix
committed cs68f126bd1a15

$ gesta brief --fix
left alone: 1 file(s) -- the working tree differs from the head and no snapshot describes it: snapshot it with `gesta changeset create`, or set it aside with `gesta stash save`
```

`--stash` adds one more action, and it takes a flag because it is the one that changes what a
person sees on disk: uncommitted work is set aside as a stash instead of refused. The work is
kept, the tree goes back to the head, and `gesta stash pop` brings it back.

```
$ gesta brief --fix --stash
stashed 2 file(s) as stash 1
$ gesta stash pop
applied stash 1 (2 file(s)): set aside by brief --fix
```

A stopped rebase is still refused even with the flag, since stashing mid rebase would hide a
conflict that has to be resolved first.

### Searching

```sh
gesta grep "read_config"                 # the working tree
gesta grep "read_config" --history       # every recorded version, deleted files included
gesta grep "hash" --word                # whole words, so `hashes` does not match
gesta grep "TODO" --path src/ --json     # a list of {path, line, rev, text}
```

`--history` is the one that has no equivalent in a working tree: the string that was deleted is
usually the one being looked for. Each distinct version is read once, so a body reached through
a hundred changesets costs one read.

An agent should use `--json` and read the locations, rather than parse a terminal's layout.

`--regex` reads the pattern as a regular expression:

```sh
gesta grep "^fn " --regex              # lines that start with a function signature
gesta grep "fn [a-z]+_config" --regex  # by shape
gesta grep "hash" --regex --word       # a regex that still respects word boundaries
```

The engine has no lookaround and no backreferences, because the Rust one does not. A pattern
that uses them is refused with the construct named and the position, rather than matching less
than you meant. Regex support is a build feature; a build without it says so instead of quietly
searching literally.

### Subrepositories

`sub add` records a path that points at another repository. The pointer holds the
remote and the changeset the child is pinned to; the working tree holds a real
checkout there.

The tree scan skips a subrepository before descending, so the child's files are
never recorded as the parent's own. That is the failure that makes nested
repositories dangerous, and it is covered by a test that asserts nothing under the
child is scanned while a sibling directory still is.

A missing child checkout is reported as `missing` and is not a deletion. Treating
it as one would let a single commit remove the pointer.

### Rebase

`rebase` replays each changeset of one branch onto another point. Each step is a
cherry-pick, so the merge logic is the one already tested; what is new is the
state between steps.

A rebase can stop part way when a pick conflicts. The state is stored, so
`--continue` and `--abort` work from a later command. Nothing is written to the
branch until a step succeeds, `--abort` returns the branch to where it started
rather than to the last successful step, and the original changesets are never
modified, so the old history stays readable.

### Cherry-pick

`cherry-pick` replays the change one changeset made onto another branch. The
three-way merge uses that changeset's own parent as the base, because the
question is what the changeset changed, not what two branches diverged on.

The pick records a new changeset rather than reusing the source id: the same id
on two branches would make every history query ambiguous. A conflicting pick
refuses, leaves the head where it was, writes the other side beside each file as
`.theirs`, and keeps your content untouched. Picking a change that is already
present records nothing.

### Bisect

`bisect` writes candidate changesets onto the working tree and asks whether each
one is good or bad. The answer can come in a later command, so a caller can test,
answer, and test again. The branch head never moves and the working tree is
restored when the search ends, whether it found the answer or was cancelled.

The order of candidates comes from the parent chain, never from creation time.
Commits made in one burst share a timestamp to the second, and a binary search
over an arbitrary order cuts the wrong half.

### Hooks

A hook is a program in `.gesta/hooks/`. Three are supported:

- `pre-commit` runs before anything is written. A non-zero exit stops the
  commit and leaves the repository untouched, so a refusal cannot half-apply.
- `post-commit` runs after the commit is durable. A non-zero exit is reported
  but does not undo the commit, because rolling back a finished write would make
  the store and the report disagree.
- `pre-land` runs before a branch merges into a shared target, which is when a
  change stops being private and the last point where a failing suite costs one
  person instead of everybody. A refusal leaves both branches untouched.

`pre-commit` and `post-commit` receive the operation and the changeset id as
arguments; `pre-land` receives the source and target branch names. All run with
the repository root as the working directory. Nothing runs unless a file with
the hook name exists, so a fresh repository executes nothing it did not ask for.

Hooks are ignored by the repository, so a clone never carries one and an
incoming bundle cannot install a program that runs on its own. Installing a hook
records its hash; a hook that changed after installation is refused rather than
executed, and `hook status` shows both hashes. Reinstalling is how a deliberate
edit is accepted.


Every read command takes `--json` (status, log, blame, history, diff, tag, ops, branch list, changeset list). Show commands print text by default because a terminal is still the common case.

## Storage

One file: `.gesta/gesta.db` (SQLite, WAL mode). No loose objects, no packfiles, no index to rebuild.

| Table | Purpose |
|---|---|
| `objects` | Content addressed blobs, zlib compressed when that shrinks the row |
| `changesets` | id, message, author, created_at, status, parent, parent2 (merges), branch, session, intent |
| `changeset_files` | Old and new hash per file inside a changeset |
| `file_versions` | Version chain per path (v1, v2, ...) |
| `blame` | Line ownership, recomputed on commit |
| `branches` | name, head changeset, origin, created_at |
| `tags` | name, changeset |
| `operations` | Pointer snapshots for `undo` |
| `ignore_rules` | Patterns added with `ignore add` |
| `remotes`, `remote_refs` | Remote urls and the last head seen per remote branch |
| `repo_state` | Key-value state such as current_branch |
| `worktree_cache` | `(path, mtime, size, hash)` per file, so a scan re-reads only what changed |

Dedup comes free from the hash: identical content is one row, however many files share it.

Compression is not applied blindly. A zlib stream carries a fixed header, so a short file grows when packed. `put_object` compares the packed size to the raw size and keeps whichever is smaller.

## Design notes

Why the shape is what it is, and what went wrong on the way: [docs/decisions.md](docs/decisions.md).

Changesets are explicit. `changeset create` snapshots the tree and `changeset commit` moves the head. An agent can look at what it is about to commit before it lands.

Blame is derived, not written per edit. On commit, `recompute_blame` walks the version chain oldest to newest and matches lines by sequence (longest common subsequence), not by content set. A line that duplicates another line keeps its own author.

Branches are pointers plus reachability. `status` and `latest_hash` walk the parent chain, so a file's current content is the newest version reachable from the head, not simply the newest version in the table.

Merge is real three way. It computes the merge base, applies both sides, writes the merged result to disk, records a changeset with two parents, and refuses to move the head if any file conflicts.

Text output is for a person reading a terminal. Anything that parses results should use `--json` or the MCP server, not scrape lines: a message containing a space or a quote would break a scraper, and a JSON parser does not care.

Every command also accepts the global `--quiet`, which suppresses stdout for the whole process while
leaving errors on stderr and the exit code unchanged. `--quiet` and `--json` are mutually exclusive: a
caller that wants a document must not also ask for silence.

## Working with git repositories

A git repository can be read into this one and written back out, without calling the git
binary. A round trip keeps the commit ids: they are the hash of the tree, the parents, the
author line and the message, so equal ids prove all four survived.

`gesta git push` and `gesta git pull` shell out to the git binary, deliberately: the objects are
exported first and then git sends them, so a token, an ssh key, a credential helper and a forge's
hooks all behave the way they already do. `gesta forge push` and `gesta forge pull` speak the
protocol themselves and need no git binary.

```sh
gesta attach .                             # in place: import this checkout, write nothing to it
gesta git import ../existing-project        # every branch, every commit
gesta git import ../existing-project --path-prefix src/
gesta git export ../git-export             # a repository git reads
gesta git export ../git-export --branch main
gesta git push git@github.com:me/project   # send to any git remote
gesta git pull https://github.com/me/project  # bring back what is new
gesta git pull https://github.com/me/project --pulls 1  # bring PR 1's head in as pull/1
```

```sh
$ gesta git import ../existing-project
imported 3 commit(s) as changesets, 5 path change(s), 0 already present
branches: feature, main

$ gesta git export ../git-export
exported 5 commit(s)
head: 028ccfd82fa6295f68053d2da35ac5ca8be11daa

$ cd ../git-export && git log --oneline --all
222e77b feature commit
028ccfd second commit
10e6dc0 first commit
```

Those ids are the same as the repository that was imported, and `git fsck` accepts the result.

Importing twice adds nothing: each changeset records the git commit it came from.

A repository whose objects are all in a pack reads the same way: the bridge reads packs directly,
so `git gc` (or `git repack -a -d`) is not a prerequisite.

## Remote over HTTP

A repository can serve itself and another machine can clone, push and pull over plain HTTP:

```bash
# machine holding the repository
gesta serve --bind 0.0.0.0 --port 8787

# another machine
gesta remote clone http://server:8787 path/to/project
gesta remote add origin http://server:8787
gesta remote push origin
gesta remote pull origin

# read any command the server can answer, without cloning
gesta --remote origin log --json
gesta --remote http://server:8787 diff --json
```

Endpoints: `GET /v1/health`, `GET /v1/ready`, `GET /v1/branches`, `GET /v1/bundle?branch=X&have=...`, `POST /v1/bundle?branch=X`, `GET /v1/file?path=&rev=`, `POST /v1/changeset`, and the read API: `GET /v1/log`, `/v1/history?path=`, `/v1/blame?path=`, `/v1/diff?changeset=` or `?from=&to=`, `/v1/grep?pattern=(&history=1)`, `/v1/merge-base?a=&b=`. A read over `--remote` prints JSON and needs `--json`. The read endpoints build their answers with the same function as the local `--json` form. They read whole-repository history, so a token scoped to particular paths or branches gets 403 there and should use `/v1/file` instead.

A push that would move the server's branch to a head not containing its current head gets a 409 and the branch stays where it was.

## TLS

`https://` works. Two ways to get a certificate:

```bash
# a private network: generate one and pin its fingerprint
gesta serve --bind 0.0.0.0 --port 8787 --tls self-signed
# prints: pin this on clients with --pin 9f2c...

# a certificate you already have
gesta serve --bind 0.0.0.0 --port 8787 --tls /etc/zf/cert.pem --key /etc/zf/key.pem
```

A client verifies against the public roots by default, so a real certificate needs no flag. For a self-signed one, pin the fingerprint once:

```bash
gesta remote clone https://server:8787 project --token <token> --pin <fingerprint>
gesta remote add origin https://server:8787 --token <token> --pin <fingerprint>
```

The pin is stored with the remote, so a later push needs no flag. It is trust on first use made explicit, not "ignore certificate errors": the handshake still has to prove possession of the key that matches the pinned certificate, and a different certificate fails with the two fingerprints printed.

Three refusals are deliberate. A client with no pin rejects a self-signed certificate. A client with the wrong pin rejects it and says which fingerprints differ. `serve --tls` without tokens refuses to start, because an encrypted port with no access control is still an open port.

rustls with the ring backend is used rather than OpenSSL, so the build gains no second C toolchain beside the bundled SQLite.

## Access control

The server has two roles. A read token may clone and pull. A write token may also push. `/v1/health` is open so a monitor can check liveness without a credential; `/v1/ready` answers whether the store can be read.

```bash
# on the serving machine
gesta remote token add write alice --hashed
# prints the token once; only its digest is stored

# on a client
gesta remote clone http://server:8787 project --token <token>
gesta remote add origin http://server:8787 --token <token>
```

Tokens live in `.gesta/auth`, one entry per line, in either form:

```text
<token>:<role>:<name>              token in clear, hashed when loaded
sha256:<digest>:<role>:<name>      only the digest on disk
```

`--hashed` writes the second form. A leaked file then cannot be replayed, because presenting the digest does not authenticate; only its preimage does. A test pins that, and another pins that a malformed digest line never matches anything.

`.gesta/` is never tracked, so tokens cannot reach a changeset.

With no tokens configured the server refuses to bind to a non-loopback address. `0.0.0.0` without tokens exits with an error instead of serving an open port. A failed authentication waits 200 ms before answering, which blunts online guessing.

A token may carry a third field with a comma separated list of path globs. A write outside that list is refused with 403 and the path named in the message:

```text
<token>:write:docbot:docs/**,README.md
```

An empty scope means every path. A pattern without a slash matches the file name at any depth, so `*.md` covers `docs/install.md` as well as `a.md`. A pattern starting with `!` is a deny rule and wins over any allow, so `docs/**,!docs/private/**` grants the tree except that directory; a scope made only of deny rules grants everything else.

## Checkpoints

An agent that dies mid-run leaves a working tree nobody chose: half an edit, a deleted file, no
record of where it was. `checkpoint` records the tree where it stands without touching it, and
`restore` puts it back.

```sh
$ gesta change a.txt                 # some tool does, anyway
$ gesta checkpoint save --note "before the rewrite"
checkpoint 1: 1 file(s) on main, session -

$ ...                            # the session crashes here
$ gesta checkpoint restore 1
restored checkpoint 1: 1 file(s) written, branch main unchanged
```

A checkpoint is not a commit: it moves no branch, writes no history, and restoring one leaves the
head where it was. `--session` (or `GESTA_SESSION`) tags the run, so `checkpoint list --session`
answers "what did this run do to the tree".

The MCP server takes one before every write tool (`gesta_fix`, `gesta_commit`,
`gesta_branch_switch`, `gesta_stash_save`, `gesta_stash_pop`, `gesta_undo`, `gesta_redo`) whether
or not the tool then succeeds, because the failure case is the one worth having a record for. It
costs 4.5 ms with one file changed and 2.9 ms when nothing moved and the save is refused, which is
cheaper than the walk a commit does next.

Two things the first version got wrong, kept here because both are easy to reintroduce. The record
was compared to the last one by the set of changed paths, so appending to a file the previous
checkpoint already listed was answered "nothing to checkpoint" - the state was dropped silently.
Hashing the changed files fixed it, and only the changed files are read. The other was a restore
that reported the files it wrote without saying the head had not moved, which reads like a branch
operation; the line now says the branch is unchanged.

## MCP server

`gesta mcp` speaks JSON-RPC 2.0 on stdin and stdout, one message per line, which is the stdio transport of the Model Context Protocol. A client discovers twenty-five tools:

| Tool | Returns |
|---|---|
| `gesta_status` | branch, head, pending changesets, tracked path count |
| `gesta_log` | changesets newest first, with limit and branch |
| `gesta_ls` | every path a revision holds, optionally under one prefix |
| `gesta_read_file` | file content at a changeset or branch, without a checkout |
| `gesta_blame` | one entry per line: line number, changeset, author |
| `gesta_diff` | structured hunks for a changeset, or the working tree |
| `gesta_merge_conflicts` | what merging a branch would conflict on, without touching anything |
| `gesta_brief` | branch, head, next state, pending, stale snapshots, stashes |
| `gesta_fix` | commits a matching snapshot, drops a stale one, or sets work aside |
| `gesta_grep` | text in the working tree, or in every recorded version |
| `gesta_create_changeset` | a pending changeset from the working tree |
| `gesta_commit` | commits a pending changeset, moves the head |
| `gesta_branch_list` | every branch with its head, and which one is current |
| `gesta_branch_create` | a branch at another branch's head, without switching |
| `gesta_branch_switch` | moves the working tree to another branch |
| `gesta_checkpoint` | records the tree where it stands, without touching it; null when nothing moved |
| `gesta_checkpoint_list` | checkpoints newest first, filtered by session |
| `gesta_checkpoint_restore` | writes a checkpoint's tree back to disk, leaving the head alone |
| `gesta_stash_save` | sets the working tree aside, optionally only some paths |
| `gesta_stash_list` | saved stashes, newest first |
| `gesta_stash_pop` | writes a stash back, refusing a path that moved since |
| `gesta_undo` | undoes the newest operation, optionally keeping the files |
| `gesta_redo` | puts back the most recently undone operation |
| `gesta_ops` | the operation log, newest first |
| `gesta_history` | every version of one path, newest first, following renames |

Every tool carries MCP annotations: the thirteen read tools set `readOnlyHint: true`, and the tools that
move the working tree or the head (commit, fix, branch switch, stash save and pop, undo, redo) set
`destructiveHint: true`. All set `openWorldHint: false`. A client can let a
read tool run without asking a person, and must ask before a tool that moves the head.

The server also answers `resources/list`, `resources/templates/list`, `resources/read`,
`resources/subscribe` and `resources/unsubscribe`. The templates are `gesta://head/{path}`,
`gesta://changeset/{id}/{path}` and `gesta://branch/{name}/{path}`. A read is UTF-8 text when the
object decodes, otherwise a base64 `blob`. Every `contents[]` entry carries `_meta` with `gesta/blob`
(the object hash) and `gesta/changeset` (the snapshot it came from): the URI names the same resource
before and after a commit, so the hash is what tells a client the bytes moved. A `gesta://changeset/`
read also answers `ttlMs: 3600000`, because a changeset never changes; head and branch reads answer
`ttlMs: 0` and are revalidated by that hash. A subscription gets one
`notifications/resources/updated` when the watched bytes change, and nothing when a commit leaves them
alone. Paths that escape the repository, including `..`, are refused with `-32602`.

```bash
gesta mcp call --list
gesta mcp call gesta_status
gesta mcp call gesta_create_changeset '{"message":"fix parser"}'
gesta mcp search changeset
```

`gesta mcp call` uses the same dispatch as the stdio server, so a shell agent without an MCP client
gets the same result. It adds no socket and no daemon. `--json` prints the structured value with
indentation.

Every successful result carries `resultType: "complete"`, which the 2026-07-28 schema requires. Every tool result also carries `structuredContent` with the JSON and the same text in `content`, so a client that only reads `content` still gets the data. A failing tool returns a JSON-RPC error with the reason, never a crash: unknown method is `-32601`, malformed JSON is `-32700`.

## Changesets without a working copy

An agent in a sandbox can write into the repository without cloning it:

```bash
curl -X POST http://server:8787/v1/changeset \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"branch":"main","message":"fix parser","author":"agent-7",
       "files":[{"path":"src/parse.rs","content":"..."}],
       "delete":["src/old.rs"],"commit":true}'
```

The blobs go straight into the object store and a changeset is recorded against the branch head. `commit: true` commits it in the same call. Nothing is written to the server's disk, so the response is not delayed by a checkout.

Two rules are enforced: a path that escapes the repository (`../`) is refused, and a path appearing twice in one request is refused because two contents for one file have no single meaning. A delete of a path that is already gone is reported in `skipped`, not silently dropped.

The comparison base is the tree the branch will have once every pending changeset commits, not just the head. Without that, a second call could not see what the first one wrote.

## Sparse checkout

A monorepo can be tens of gigabytes, and an agent that needs one module should not pay for the rest.

```bash
gesta sparse set crates/api docs/**
gesta sparse list
gesta sparse clear
```

A directory prefix selects its subtree, `**` crosses separators, and a pattern with no slash matches a file name at any depth.

The failure mode that matters is not "fewer files on disk". A file that is in the branch tree but was never written looks exactly like a file somebody deleted, so a naive scan would report the rest of the repository as deleted and the next commit would wipe it. The scope is applied to both sides of the comparison: the scan ignores disk paths outside it, and the deleted computation ignores committed paths outside it. Two checks in `bench/sparse.py` exist only for that, including a scope that matches nothing.

## Structured conflicts

Markers are readable by a person and awkward for an agent. `branch conflicts` reports the same conflict as data, without touching the working tree:

```bash
gesta branch conflicts feature --target main
```

Each file carries `ours`, `theirs` and `base` in full, plus one entry per conflicting region with `ours_start`, `ours_end`, `theirs_start`, `theirs_end`, the lines from each side, and three lines of context either way. An agent can choose per region and write the answer directly.

The same shape comes from `branch merge --json` and from the MCP tool `gesta_merge_conflicts`.

## Delta compression

A 500 KB file edited fifty times stores fifty versions. Storing each one whole costs fifty compressions of a file that changed in one line, so an object may be stored as a delta against the previous version of the same path: copy runs plus inserted lines, the same idea as a git packfile.

Two rules keep it safe. A delta is kept only when it is smaller than the compressed whole object, measured rather than assumed. And the delta is verified by rebuilding the target and comparing, so a bad encode returns nothing instead of storing a wrong version. On read, the rebuilt object is checked against its SHA-256 and a mismatch is an error, never silent corruption.

Measured on a 558 KB file edited one line fifty times: git's `.git` for the same history is 886 KB and
this tree's database is 148 KB, so **0.17x git**. `bench/history_size.py` prints the ratio and checks
three properties on the result: the delta keeps history to a sane multiple of git, it beats storing
every version whole (52,890 bytes stored against 27,900,541 raw), and `stats` reports the delta bytes
rather than hiding them.

## Release gate

`bench/gate.py` is the single command that decides whether a version may be published. Each step is a real command with a real exit code:

```bash
python3 bench/gate.py            # all steps
python3 bench/gate.py audit      # one step
```

Three outcomes, three exit codes: every check passed, a check failed, or a check did not run. A
step name that matches nothing is refused with a suggestion rather than selecting an empty set, and
a check whose tool is missing is reported as a check that did not run instead of as a pass. A gate
that cannot tell "verified" from "not examined" reports on work nobody did.

| Step | Fails when |
|---|---|
| build | the release build does not finish |
| test | any unit test fails |
| clippy | any warning appears |
| audit | `cargo audit` reports an advisory |
| osv | `osv-scanner` reports an issue |
| coverage | line coverage drops below 55% |
| panics | `unwrap`, `expect`, `panic!`, `unreachable!` or `todo!` appears in production code |
| secrets | a key-shaped string or a credential assignment appears in `src` |
| paths | the guard against `../` in a remote path is gone |
| sql | SQL is assembled with `format!` outside the one placeholder helper |
| suites | any of the nine end to end suites fails |
| bughunter | an adversarial scenario fails |
| harness | a task passes without the work being done, or the reference answer fails |

Two of these exist because the first run of the gate found a real defect, which is the point of having it.

Dependency advisories found on the first run and closed: RUSTSEC-2026-0459 in the bundled SQLite (rusqlite 0.32 to 0.43) and RUSTSEC-2025-0134, an unmaintained PEM parser. The PEM parser is now in `tls.rs`, with eight tests on the base64 decoder because that is the kind of code that fails quietly.

Line coverage, measured with `cargo-llvm-cov --release --summary-only`: 60.64%. `cli.rs` and `cli_remote.rs` show 0% because unit tests never call them; the bench suites run the real binary instead, which is why the gate includes them.

## Verification

```bash
cargo test --release              # 417 unit tests
python3 bench/replace_git.py      # 20 end to end capability checks
python3 bench/http_remote.py      # 11 checks over a real socket
python3 bench/http_auth.py        # 18 checks on tokens and roles
python3 bench/mcp_json.py         # 23 checks on the MCP server and --json
python3 bench/api_changeset.py    # 13 checks on remote changesets and path scope
python3 bench/concurrency.py      # 8 checks on parallel snapshots and commits
python3 bench/scale.py            # an ordinary commit, against git
python3 bench/rebuild_cost.py     # the rebuild a merge and a land pay
python3 bench/conflicts.py        # 13 checks on structured conflict reports
python3 bench/sparse.py           # 16 checks on sparse checkout safety
python3 bench/tls.py              # 12 checks on TLS, including refusals
python3 bench/delta_vs_git.py     # disk usage against git on a long edit history
python3 bench/gate.py             # the release gate: 13 steps, exits non-zero on any failure
python3 bench/size_compare.py     # disk usage against git
python3 bench/bench.py            # speed baseline
```

What the suites cover, and why each check exists:

| Suite | Covers |
|---|---|
| unit | hashing, compressed object store, id allocation under concurrency, graph reachability across both parents of a merge, merge base, blame by sequence, glob matching, bundle serialisation, HTTP parsing, undo |
| `replace_git.py` | commit, diff, restore, show, deletion tracking, gitignore, disjoint merge, conflicted merge, branch switch, undo, tag, clone, push, fsck, compression, duplicate line blame, empty commit, binary reporting, large history, 8 concurrent snapshots |
| `http_remote.py` | server health, branch listing, clone, ignored files, push, landing on disk, refused rewind, pull with merge, second clone, 404 on unknown branch, https refusal |
| `http_auth.py` | token generation, hashed storage, anonymous refusal, read token cannot push, write token pushes, public bind without tokens refused |

## Performance

Measured in the workspace container, release build, on 10/12. `changeset create` plus `changeset
commit` are two processes, so the first row is two program starts and not one.

| Operation | 2,000 files | 5,000 files, 200 changesets |
|---|---|---|
| `changeset create` + `commit` | 135-210 ms (five rounds) | 117 ms |
| `status` | 54-66 ms (five rounds, clean) | 54 ms |
| `blame` (201 versions of one file) | 25-38 ms | 26 ms |
| `log --limit 5` | 25-31 ms | 14 ms |
| `remote clone` over HTTP | 0.3 s | 0.3 s (5,000 files) |
| `status` on 8,000 files, one file edited | - | 483 ms, 7,999 from the stat cache |
| `status` on 100,000 files, nothing edited | - | 191 ms median |
| `commit` of 100,000 new files in one changeset | - | 5,754 ms |

The 2,000-file column was re-measured on 10/12 and every figure moved up: it read 54 ms for
create+commit and 45 ms for `status`, and on this container the same shape reads 135-210 ms and
54-66 ms. The older pair is not reproducible here. The 5,000-file column and the three rows below it
are older measurements kept as recorded, marked with the date they were taken rather than presented as
current.

The 8,000 file figure is older than the 100,000 one: the cache now prunes by walking the live tree
instead of staging every path in a temp table, and a commit no longer asks a per-file question that
scanned the whole changeset. `status` is the one operation that still grows with the tree, because
it has to answer what changed on disk.

An earlier version of `status` and `changeset create` asked for the committed hash of each file separately, and each lookup re-walked the whole parent chain. That made both operations quadratic in history depth: on 3,000 files, `status` took 55 ms at one changeset, 878 ms at fifty, and 6.8 s at two hundred. They now fetch the committed tree in one ranked query, so the cost no longer depends on how deep the history is.

Disk usage, 21 versions of a 42 KB file edited one line at a time: **93 KB** against git's 79 KB, so
**1.18x** (8.9x before compression). A tree of 1,000 tiny files costs **2.66x** git (461 KB against
173 KB), because per-row overhead dominates when each object is a few dozen bytes. Both numbers are from
`bench/size_compare.py`, reading the binary from the container's own disk, measured on 10/12.

`blame` does not slow down as history grows. It reads the precomputed table instead of replaying versions.

## Usage harness

`bench/harness` measures whether a person or an agent can do a day of version-control work with
gesta, rather than whether a command returns a number.

```bash
python3 bench/harness/run.py             # every task
python3 bench/harness/run.py --task tags # one task, and nothing if the name is wrong
python3 bench/harness/run.py --selftest  # does any check pass without the work?
```

Every task carries a goal, a setup that builds a starting repository, a reference answer, and
checks. The reference answer is what makes the checks meaningful: a check that has never been
passed cannot be told apart from a broken one. `--selftest` is the other half, running each setup
with no work done and requiring that not every check passes, because a check that always passes
measures agreement with itself.

A task ends as passed, failed, timed out, or broken, and the last two are recorded as their own
outcomes. A run stopped by a clock says nothing about the work, and scoring it as a wrong answer
blames the tool for the budget.

Commands run in a scrubbed environment: an allowlist plus an explicit list, with a secret-shaped
name dropped even when listed. Credentials are not on either list.

Writing this found three checks that performed the goal instead of verifying it, and one stash task
that could not tell its result from its starting state.

## Limitations

- **TLS needs a certificate you supply or pin.** `serve --tls self-signed` works on a private network once a client pins the fingerprint; a public deployment needs a real certificate from a CA.
- **A token is revoked by name and the running server honours it on the next request.** `remote token remove <name|last-four>` and `remote token rotate <name>` both write `.gesta/auth`, and `gesta serve` reads that file on every request rather than caching it at start, so neither needs a restart. Measured on a real socket: a `GET /v1/branches` with a valid token answered 200, `token remove` ran, and the same token answered 401 with no server restart and no other change.
- **SSH works through the system `ssh`; `serve` is not an SSH server.** `forge pull` and `forge push` run `git-upload-pack` / `git-receive-pack` over the user's own `ssh`, so `ssh://` and `git@host:path` remotes work and inherit keys, config and agent. `serve --stdio` speaks the protocol an sshd runs as a forced command, taking `git-upload-pack` or `git-receive-pack` from `SSH_ORIGINAL_COMMAND`; `serve` itself does not accept an SSH connection.
- **Small files cost more than git, and how much depends on what they share.** Between 2.40x and 2.92x
  for 1000 files, both stores compacted, measured on 18/12 by `bench/storage_real.py`: 2.40x when nothing
  is shared, 2.92x when every file carries the same 200-line prologue, 2.61x for small JSON of the same
  shape. The shared case is the worst because git stores one delta per file against the previous one and
  this tool stores each body whole. Earlier versions of this line said 5.6x, 14.91x, and then 4.0x to
  8.1x; all three are stale, and the 14.91x did not follow from the numbers printed beside it. On a real tree the ratio is far better: a markdown vault of 10,669 files costs 1.36x, down from 10.16x, because blame held one row per line and ranges replaced it. Packing several objects into one row was built and measured and made the file larger, because a pointer into a segment is a hash, two integers and a row header.
- **A commit costs 1.16x what git costs at 100 files, 1.35x at 500 and 2.13x at 2,000.** Seven commits
  per side, one file changed per commit, median: 7.8 vs 6.7 ms, 9.1 vs 6.7 ms, 21.3 vs 10.0 ms, measured
  on 12/12. The gap is the design paying for blame at write time instead of read time: a commit reads the
  previous version and runs a line diff so `blame` answers without walking history, and the scan that finds
  what changed is what grows with the tree. This line said 13x at 500 files and 7x at 2,000; that was a
  broken measurement, not an earlier version, and the numbers beside it were not comparable to git's.
  `log` and `blame` are level with git or faster. `status` is 1.83x on 5,000 files (12.4 vs 6.8 ms) and
  1.51x on 100,000 (117.0 vs 77.5 ms), measured on 16/12; on a clean 100,000-file tree the packed cache
  answers all paths with 0 re-hashed files, so the remaining cost is the walk and stat of the live tree.
  With `gesta watch` running the same tree answers in 33.6 ms against git's 75.3 ms (0.45x).
- **Blame is line-sequence based.** A line moved and edited in the same commit loses its original author. A line that only moved keeps its author, and a file renamed with no edit keeps its whole history, including across a merge.
- **Binary files are stored but not diffed.** They are kept raw and restored byte for byte, and `blame` has nothing to attribute for them. A binary at or above 4 MB, or any path a `.gitattributes` rule marks `large`, lives beside the database in `.gesta/objects/aa/rest` rather than inside a table, so a backup or a `VACUUM` stops paying for it. A tree that holds one exports to git as a three-line LFS pointer, and `gesta serve` answers the batch API and the object route a client uses to resolve it. The lock API is present: list, create and release are served, and `bench/lfs_locks.py` passes 12 of 12 checks. The batch API and object route are `basic`; `serve --stdio` also answers the pure SSH `git-lfs-transfer` protocol over pkt-line, and no external `custom` adapter is launched. See `docs/lfs.md`.
- **Submodules survive an import and an export.** A git submodule is recorded as a pointer (mode 160000) and restored as one. The parent never records the child's files, and the child clones at its pin. The child is still a separate repository. `gesta serve` proxies a listed child's git smart-HTTP endpoints when its URL and path are recorded in `<repo>/.gesta/submodules`, using the parent's tokens and audit rules; a listed child that is missing answers 404 instead of falling back to the parent.
- **Both git object formats, import/export and wire.** A repository made with `git init --object-format=sha256` imports and exports, and a round trip keeps the commit name: 64-character oids are carried through the tree parser, the tree writer and the name a commit is given. `gesta serve` advertises the store's `object-format`, sends 64-character refs, and writes sha256 pack and index checksums; `git clone` over v0 and v2 works against a SHA-256 store. `gesta stats` reports the format a store's names are in.
- **`gesta backup` / `gesta restore-repo` copy the whole store, not one branch.** Every branch, tag and blame range, verified before it replaces anything. See `docs/backup.md`.
- **`gesta serve` answers the git protocol well enough to clone and push.** `git clone` and `git push` against `http://host/git/repo` with a plain git client, over v0 or v2, with `multi_ack_detailed` negotiation and delta compression in the packs.
- **`gesta forge push` pushes to GitHub, GitLab or Gitea with no git binary.** Three HTTP requests, the same ones git makes: read the advertisement, send the commands and a pack, read the report-status. Verified by pushing to this tool's own server and cloning the result with real git. One branch by default, every branch with `--all` in one request and one pack; a non-fast-forward update is refused locally unless `--force` is passed; `gesta forge pull` fetches a branch from a forge. See `docs/forge.md`.
- **`gc` groups objects into shared compressed streams.** 50 to a group, sorted by size, because that gets 1.36x of the 1.50x available. Each object keeps its own row and hash.
- **Secret scanning refuses a commit rather than warning.** Rules, entropy floors and an allowlist; no network validation, because a tool that makes a key authenticate has sent the key somewhere.
- **`.gitattributes` covers line endings and the LFS filter.** `text`, `-text`/`binary`, `eol=lf`, `eol=crlf` and `filter=lfs` are honoured; other filter programs, diff drivers and merge drivers are recorded, not executed, because a cloned rule is attacker-controlled.
- **Conflicts are resolved by editing files**, then committing the result. There is no interactive resolver.
- **Large histories are measured to 100,000 files, not past it.** Behaviour up to 100,000 files is measured (`docs/limits.md`): a one file commit costs 1.03x more in a repository 100x larger, against 14.34x for git. A commit of 100,000 new files in one changeset took 5,754 ms. History *depth* is measured to 10,000 changesets (`bench/long_history.py --max 10000`, 2026-12-17): a fixed twenty line commit costs 6.6 ms at 100 and 16.3 ms at 10,000 (2.46x for 100x history; startup 2.9 to 7.3 ms, scan 5.8 to 9.7 ms, database 0.2 to 9.4 MB) - sublinear, not flat. A repository older than about 27 years of daily commits is not measured.

## Layout

```
src/main.rs        CLI definitions and the dispatcher
src/cli.rs         command handlers
src/cli_remote.rs  remote, fsck, stats, ignore, serve handlers
src/repo.rs        changeset lifecycle, blame, merge, checkout
src/store.rs       schema, compressed object store, graph queries
src/merge.rs       line diff and three way merge
src/remote.rs      bundle format and application
src/http.rs        HTTP server and client
src/ops.rs         operation log and undo
src/worktree.rs    ignore matching and file scanning
src/cache.rs       working tree scan with a (mtime, size, hash) cache
src/content.rs     changesets built from supplied content, no working tree
src/json.rs        JSON writer and parser, no serde
src/mcp.rs         MCP server over stdio
src/conflict.rs    structured conflict reports
src/sparse.rs      working set patterns and sparse checkout
src/delta.rs       line delta encode, apply, serialise
src/tls.rs         TLS server and client, certificate pinning
```

Build environment: Rust 1.100.0. `Dockerfile` builds the same binary in two stages and ships it on
`gcr.io/distroless/cc-debian12:nonroot`, which carries glibc and nothing else: no shell, no package
manager, no CA bundle (TLS roots are compiled in).

```sh
docker build -t gesta .
docker run --rm -v "$PWD:/repo" gesta status
```

The binary links only `libc`, `libm` and `libgcc_s`, so the runtime stage needs no other library.
The image runs as the `nonroot` user and owns `/repo`; a bind-mounted repository must be writable
by that user, so a host directory owned by a different account needs its permissions adjusted
before the container can write into it.

## Correctness guarantees

Each of these is pinned by a test, and each one exists because the first implementation got it wrong.

- **Ids are unique.** Allocation mixes a SQLite-side counter (`RETURNING` on an upsert) with the message, author and a sequence, so concurrent agents writing the same message in the same second still get distinct ids.
- **Commits are atomic.** File versions, blame, the changeset status and the branch head move inside one transaction. A missing object aborts the whole commit.
- **History does not inflate.** A snapshot matching the recorded content adds no version, and version numbers stay contiguous.
- **No changeset is orphaned.** A pending changeset is re-parented onto the live head at commit time, so two snapshots taken while the branch was empty still chain instead of forking.
- **Diffs keep order and repeats.** `line_diff` works on an alignment, so duplicates are reported where they occur.
- **Binary files are reported, not dropped.** They show up in `status` and in `changeset create` output.
- **SQL errors propagate.** No `unwrap_or` masks a failed query.
- **Unattributed lines are marked.** `blame` prints `?` and a warning instead of inventing an owner.
- **A push cannot rewind a branch.** The server applies the bundle, checks that the incoming head contains the previous one, and rolls the ref back if it does not.
- **A pull cannot delete local work.** Fetching applies objects without touching the branch, then merges a tracking branch into the local one.
- **Concurrent writers succeed.** `busy_timeout` covers a reader waiting for a writer but not two writers arriving at once, so mutating commands retry a busy database with a growing pause. Before that, 20 parallel commits produced 19 `database is locked` failures; now all 20 land.
- **A deleted file stays deleted.** Content lookups read `changeset_files`, where a deletion is a row with no hash, not `file_versions`, which has no row for a deletion at all. Reading versions alone resurrected deleted files.
- **A queued changeset is visible to the next one.** The base for a new changeset is the effective tree, so a second API call can edit or delete what the first one wrote before either is committed.
- **A sparse scope never deletes anything.** A path outside the working set is not on disk by design, so its absence is not a deletion; reporting it as one would let one commit remove the rest of the repository.
- **A delta is verified before it is used.** Encoding rebuilds the target, and reading re-checks the hash, so a corrupt delta is an error rather than wrong content.
- **A custom certificate verifier still proves key possession.** Pinning a fingerprint skips the chain check, not the handshake signature.
- **A revision can be a branch, a tag or a changeset.** One resolver answers all three, so `show main:x.txt` reads the branch head instead of reporting a file that is plainly there.

## Status

Usable for one developer or a set of agents, on one machine, on a private network over TLS, or by agents that never check out the tree. A markdown vault of 10,669 files costs 1.36x git in disk, down from 10.16x after blame storage moved from one row per line to ranges; 1000 tiny files cost 2.28x to 2.75x, measured by `bench/storage_real.py`. A plain `git clone` and a plain `git push` work against `gesta serve`, over v0 and v2 with delta packs, and `serve --stdio` serves the same protocol under sshd. Still not a full git replacement: two writable stores can follow each other with `remote replicate --bidirectional`, but a diverged branch is reported rather than merged automatically, and a mount outside Windows uses `fuser` on Linux and NFS on macOS (measured on Linux: 58 ms to attach a 206 file tree, `diff -r` byte-identical, writes refused). The LFS lock API and submodules do exist - list, create and release pass 12 of 12 checks on a real socket, and a submodule survives an import and an export as a gitlink - so a sentence that says they do not is the kind of claim this file is supposed to be the last place to find. The version number lives in `Cargo.toml`; one written here goes stale on the next release.

`CHANGELOG.md` says what changed at each version; `docs/limits.md` says what it deliberately does not do; `docs/decisions.md` says why each design choice was made, and closes with a comparison against Anthropic's Scion that names what this repository takes from it and what it declines.

## Contributing

The project is MIT and takes patches from anyone. `CONTRIBUTING.md` has the build commands, what a
change needs before it is read, and what gets refused. The short version: a test that fails without
your change, and a commit message that explains the defect rather than the file.

- **Bug or feature**: open an issue, or a pull request directly if the change is small.
- **Question, or an idea you are not sure about**: Discussions, so it does not become a permanent
  issue that nobody closes.
- **A vulnerability**: do not open an issue. Use the Security tab, "Report a vulnerability". See
  `SECURITY.md` for what is in scope and what is deliberately out of it.
- **Behaviour in this file that a contributor may not share**: `CODE_OF_CONDUCT.md`.

## License

MIT. See `LICENSE`.

The copyright notice names 7EN Labs. That does not limit what you may do with the code: MIT lets you
fork it, modify it, ship it commercially, and publish it under your own name, provided the copyright
and permission notices travel with it.

Contributions are accepted under the same MIT terms, with no contributor licence agreement and no
copyright assignment. Your patch stays yours; the licence is what lets it go into this repository.
