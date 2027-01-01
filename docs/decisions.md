# Decisions

## A Prolly tree is not worth replacing the flat branch tree here

Dolt stores table data in a Prolly tree - a content-addressed B-tree - so that comparing two
versions scales with the difference instead of with the data. The argument is structural and
correct: every subtree two versions share has the same root hash, so a diff descends only into what
changed. It is also the reason Dolt could not have used a plain B-tree, whose structure depends on
insertion order and therefore cannot be shared between two versions at all.

This store keeps `branch_tree` as a flat table of `(branch, path, hash)`, and comparing two branches
reads both sets and diffs them. By the structural argument that is the wrong shape.

Measured with `bench/branch_diff_cost.py`, on trees of 200, 1000 and 4000 paths, asking what
separates `main` from a side branch:

| paths | changed paths | diff |
|---|---|---|
| 200 | 1 | 32.2 ms |
| 200 | 20 | 48.7 ms |
| 1000 | 1 | 31.1 ms |
| 1000 | 100 | 34.1 ms |
| 4000 | 1 | 87.3 ms |
| 4000 | 400 | 43.2 ms |

The cost does not track the tree. A twentyfold larger tree with a four hundredfold larger change
costs about the same, and the differences between rows are startup noise rather than a slope: one
path changed in a 4000 path tree is slower than four hundred changed in the same tree, which is not
a property of any data structure.

That measurement is the whole answer. The structural gap is real and would matter at a size this
store has not been shown to reach, and replacing the branch tree is the largest change on the list -
a new table shape, a new write path, a migration, and every reader audited. A change that large,
made for a cost that cannot be shown at a hundredth of the size where it would appear, is the kind
of work that reads as progress and delivers nothing measurable.

What would reopen this: a repository where a branch diff takes more than a second, or a measurement
showing the per-path cost rising with the tree rather than staying flat. Neither exists today. The
bench stays in the tree so the next person can re-run it rather than argue from the analogy.


Every choice that shaped this program, with the reason it was made. Each one can be revisited.
The numbers are for reference in a discussion, not an ordering.

This is not a changelog. A changelog says what changed; this says why the shape is what it is.
Where a decision was reversed or a diagnosis was wrong, that is recorded too, because a decision
without its mistakes reads as if it were obvious.

## Shape of the program

| # | Decision | Reason |
|---|---|---|
| S1 | One binary, no daemon, no service, no account. | An agent on a laptop is the target. Anything that has to be started is something that can be down. |
| S2 | SQLite as the store, bundled so no system library is needed. | One file to copy, one file to back up, and transactions for free. A directory of loose object files cannot give an atomic commit without its own locking layer. |
| S3 | Every command works without a network. | A repository is local first. Remotes are transport, not the model. |
| S4 | The cost of a commit follows the size of the change, not the size of the repository. | The rule everything else bends around. A tree rebuilt per commit is the difference between an agent committing forty times a task and not committing at all. |

## The cost rule

| # | Decision | Reason |
|---|---|---|
| C1 | `set_branch_head` updates the branch tree incrementally from the changeset's own file list. | The one operation an agent does most must not cost the size of the repository. Measured with `bench/scale.py` (median of three rounds, binary read from the container's own disk): an ordinary one file commit goes from 28.7 ms at 500 files to 54.3 ms at 8000, which is 1.89x for a repository 16 times larger, with the middle half of samples inside 5 to 12 percent. |
| G1 | Git import and export are written against the documented object format, not by calling the git binary. | A bridge that shells out cannot run where git is not installed, which is the machine an agent works on. A round trip proves the format is right: equal commit ids mean the tree, the parents, the author line and the message all match, because the id is the hash of those four. |
| G2 | An import records the git commit id it came from. | Importing the same repository twice adds nothing, and a later export can tell which changesets came from git. |
| C1b | The rebuild is kept, and costs the size of the repository. | A merge, a land and a remote apply cannot carry the tree forward, so they rebuild it from history. Measured with `bench/rebuild_cost.py`: 22.7 ms at 500 files, 57.2 ms at 2000, 187.8 ms at 8000, which is 8.26x for 16 times the files. That is the price of the correctness the fallback buys, and it is why the common path does not take it. |
| C2 | The incremental path falls back to a rebuild when the changeset's parent is not the previous head. | Merge, undo and remote apply all re-parent. Updating incrementally across a re-parent would silently write a wrong tree. |
| C3 | Deltas are capped at a chain of 16. | An unbounded chain makes a read walk the whole history. The cap bounds a read and keeps the compression that matters. |
| C4 | `status` reads a maintained table instead of rebuilding the committed tree. | Rebuilding ran on every `status` and every `diff`, so the saving lands on the most frequent command. The 2 ms figure from the original change has not been reproduced since, and a `status` on 500 files now measures about 30 ms in total, which the note below explains is not comparable. A number that cannot be reproduced is recorded as such rather than repeated. |
| C5 | The stat cache exists, and a file younger than a small window is re-read rather than trusted. | A cache hit needs size and mtime to match. A file written in the same clock tick as the last read has an mtime that proves nothing. |

## Evidence over claims

| # | Decision | Reason |
|---|---|---|
| E1 | `fsck --worktree` hashes every tracked path and compares it to the disk. | A check that reads the database and not the disk is half a check. It is opt in because it reads every file. |
| E2 | `fsck --worktree` never reports a file the user made, a path outside the sparse scope, or a branch that is not current. | A check that cries wolf is turned off. Three tests hold that line. |
| E3 | A revert raises a change's risk score and never lowers it. | A rule that can quietly hide a change someone wanted to see is worse than a noisy one. |
| E4 | `land` materialises the working tree when the target branch is the checked-out one. | Without it the head moved and the disk did not: `show main:a.txt` returned the new content while `status` called the file deleted. |
| E5 | A shallow clone carries a snapshot of the head tree inside the bundle. | Truncating the history is exactly removing the changesets that created the old files. Restoring from the chain gave 5 files out of 200. |
| E6 | Bundle completeness counts the snapshot and every object the snapshot names. | A head that had not moved left its objects out of the bundle, so the bundle contradicted itself. |

## Things that must not be lost

| # | Decision | Reason |
|---|---|---|
| K1 | A stash records a deletion as a row with no hash. | Collecting only added and modified paths reported "nothing to stash" when the only change was a removal, and the intent to delete disappeared on the next branch switch. |
| K2 | A three way merge refuses to append a replacement that is already the tail of what was emitted. | Two sides expanding adjacent lines to the same content produced the line twice with no conflict reported. |
| K3 | Merge overlap is decided by the content the regions produce, not by where they sit. | Two wrong fixes came first: skipping hunks inside an already handled region broke a merge into an empty base, and treating a partial overlap as a conflict never fired because the regions are adjacent. |
| K4 | `undo` restores the working tree and the database row together. | An undo that leaves the disk ahead of the head is a silent divergence. |
| K5 | `--fix` refuses anything a person's judgement could change, and names the command. | A fix that silently skips work is worse than no fix, because the caller believes the state is clean. |
| K6 | Setting uncommitted work aside takes an explicit flag. | Committing a snapshot is safe because the snapshot describes the disk. A stash is safe because it keeps the work. Removing someone's unfinished edit from the tree is not safe, so it is never the default. |

## Secrets and transport

| # | Decision | Reason |
|---|---|---|
| P1 | A secret never appears in `argv`, in a URL, or in the repository. | `argv` is readable through `ps` and lands in shell history. A URL is logged by every proxy on the path. |
| P2 | The secret store is one file per user, not per repository. | A repository can be copied or pushed; the credential must not travel with it. |
| P3 | Credentials are read from the environment first, then the sealed store. | The environment is what a test or a one-off job sets; the store is what a person sets once and forgets. |
| P4 | The sealed store uses ChaCha20-Poly1305 with a single pass KDF. | The threat model is a leaked backup, not an attacker holding the file and a GPU. The single pass is stated rather than hidden. |
| P5 | `S3Config` has no `Debug`. | It holds the secret key, and a derived `Debug` prints it in any panic message. The test avoids needing it rather than adding it for convenience. |
| P6 | A plain `http://` endpoint is refused except on loopback. | The signature names the key, covers the payload and can be replayed inside its signing window. Loopback is allowed because a local test server cannot be read by anyone else. |
| P7 | The S3 remote is kept. | It is the only remote that needs no listening process. It costs 719 lines across `s3.rs` and `sigv4.rs` and one gate step. Measured from two builds, the TLS feature adds 1.63 MB (6,065,400 to 7,695,864 bytes), and that cost belongs to the HTTPS remote, which needs it on its own; S3 reuses it. |

## The interface an agent meets

| # | Decision | Reason |
|---|---|---|
| A1 | `brief` returns a named state, not a paragraph. | A program branches on `commit-work`; a summary gets read once and forgotten. |
| A2 | A stopped rebase outranks everything in `brief`. | Nothing else is safe until it is finished. |
| A3 | New work beyond a snapshot outranks committing that snapshot. | The snapshot does not describe the new file, so committing it would drop the file. |
| A4 | `grep --history` reads each distinct version once. | Reading per changeset repeated the whole history, which is the difference between a search that finishes and one that does not. |
| A5 | Search and state are exposed over MCP as well as from a shell. | The protocol is how an agent reaches the tool. A capability only a shell can reach is a capability the agent effectively lacks. |
| A6 | Every JSON object carries `schema: gesta@1`, including MCP results. | A renamed field breaks a caller silently: it keeps running and reads the wrong value. |
| A7 | A top-level list stays a bare list, and `--envelope` asks for the versioned object. | A list cannot carry a key, and wrapping it would break the pipes people already write. |
| A8 | `grep --regex` is a separate feature from the default build. | A build that only needs literal search keeps a smaller binary. A pattern the engine cannot express is refused with the construct named. |
| A9 | `changeset commit` takes no id when exactly one changeset is pending. | The shortest session is create-then-commit, and requiring the id there made the second call fail on a value the program already had. Measured: four plausible attempts before the right form, each a lost turn. With several pending the id stays required, because choosing silently commits work the caller did not name. |
| A10 | A refusal names the reading the command used, and the three readings are separate sentences. | `show nope` is a path against the current branch, `show nosuch:a.txt` names a revision, and a repository with no changesets has no tree at all. One message covering all three sends the reader to look at whichever part was never in question. Collapsing the colon case into the file case is what the gate's `errors` step caught. |
| A11 | A refusal lists the names that do exist. | `rebase nosuchbranch` said `no such changeset`, an argument that accepts a branch, a tag or a changeset, and named nothing the reader could compare against. The list is what turns a typo into the next attempt. |
| A12 | `checkout` defaults to the whole tree; `restore` keeps its argument required. | The two have opposite failure modes. Writing the branch out cannot lose uncommitted work, because the branch already holds those files. Discarding cannot be undone, so a default there would fire on a typo. Neither path deletes an untracked file, checked end to end. |
| A13 | A rebase reports a removed path that another file still mentions, and the comparison base is the tree it moved onto. | A deletion and a reference to the deleted name, made in parallel, apply cleanly because they touch different files, so no conflict reports them. Comparing against the branch's own past misses it: the deletion may predate the rebase. The report is not an error, and it says so, because a reader who thinks the rebase failed reaches for `--abort`. Matching is delimited so `myutil.sh` is not a mention of `util.sh`; a warning that fires on substrings is a warning people skip. |
| A14 | A stopped rebase re-applies the paths that did not conflict before recording the resolution. | Replay returns at the first conflict, so every other path the changeset touched is still at its base value on disk, and recording the tree records a deleted file as present. A rewrite hides this because the next snapshot records whatever is on disk; a deletion is the change whose mark is an absence, so it vanished with no error. The conflict set is saved with the session so the continuation does not have to re-derive it from the state it is recording. |
| A15 | A missing argument is answered with one line the parser cannot write, added at the parse site rather than by making 37 fields optional across nine files. | clap already prints `Usage: gesta changeset create <MESSAGE>`, which names the shape to a reader who reads usage lines and nothing to a reader who does not. Three sweeps fixed the commands that came to mind and each reported no work left; the real count was 45 of 128, because the first two sweeps only looked at top-level names and the third added eleven while 60 subcommands went unchecked. The first attempt declared the arguments optional, which compiled to 37 signature errors across nine files and reached public functions for no reason: the message is one sentence in one place. `try_parse` catches the outcome and appends an example from a table of 51 entries. `bench/refusals.py` reads the command list from `--help` including one level of subcommand, and fails on the previous commit naming all 45, which is the only evidence that a check of this kind is worth having. |
| A16 | `serve` handles SIGTERM and SIGINT, with the blocking accept on its own thread and the wait on the main thread. | A blocking `accept` cannot be interrupted by a flag, and without a handler both signals were ignored outright. The visible cost was not a hung server: it was that every bench that starts a server and calls `terminate()` leaked one, because the signal went nowhere and the process outlived its parent. Two thousand had accumulated, holding twelve gigabytes and every port they had bound. Two wrong shapes came first: a non-blocking socket polled every 100 ms with the stop check before `accept` added exactly that interval to every request, measured 101.2 ms median against 100 ms, and checking after `accept` still slept while idle. The thread shape costs nothing because the process ends when the main thread returns, ending the accept thread with it: 0.2 ms median. The handler does one relaxed atomic store, which is all that is safe in signal context. |
| A17 | The wait after the accept thread has no deadline, and a timed-out wait is retried rather than read as a stop. | The first version passed `from_secs(86_400)` to `wait_for_stop` and fell through to `Ok(())` when it returned. A server up for a day therefore shut down on its own, printed nothing, and exited 0. A supervisor that reads only the exit status sees a clean stop and does not restart, so the port goes dark with no failure recorded anywhere. The wait already takes a timeout so its caller can wake periodically, which means `false` cannot be distinguished from a stop by the caller unless the caller keeps asking. `wait_until_stopped` loops until the wait reports a stop, waking once a minute rather than once a second. The decision is a separate function taking the wait as a parameter so it can be tested without waiting a day: the test makes the wait time out three times and asserts it is called four times, which fails on the single-shot shape with `left: 1, right: 4`. |
| A18 | The ancestry walk is checked by counting SQLite statements, not by timing two commands and subtracting one from the other. | The two benches this replaces (`merge_base_cost.py`, `history_slope.py`) measured a command against `status` as a startup baseline and subtracted. On this host `status` alternates between 23 ms and 120 ms inside one run of twenty-five samples, so a walk under 10 ms cannot be separated from startup at any sample count, and both steps were loosened to accept "cannot separate" as a pass, which is a step that can no longer fail on the defect it was written for. Worse, the property is already guaranteed by the type: `walk_ancestors` takes `&ParentMap`, not `&Connection`, so the walk cannot read a row however it is written, and a timer was measuring something that cannot regress. `rusqlite`'s `trace` feature gives `SQLITE_TRACE_STMT`, so the test asks the same question as a count: `merge_bases` over a fork on 8 changesets and on 400 must start the same number of statements. Shipped it is 4 and 4; with the per-step read put back, 13 and 405, so the check fails on the exact regression it exists for and passes on the code. A count has no timing in it, which is why it can be a gate step on a shared machine. |
| A19 | A file holding a credential is written 0600 at creation by one shared helper, and a token selector means one entry or a refusal. | Three places stored a secret and each answered the permission question alone: the secret store and the TLS key were 0600, `.gesta/auth` was `fs::write` and therefore 0644 under the usual umask, holding serve tokens in clear unless `--hashed` was used. Setting the mode after the write leaves the file readable for the width of the write, so the mode is passed to `OpenOptions` and applies before the content lands. The TLS key path used `let _ = set_permissions`, which would have left a key at 0644 with nothing reported; it now propagates. Separately, `token rotate` took the first entry whose secret ended with the selector while `token remove` deleted every entry matching the same text, so one selector rotated one token and deleted two, and a one-character selector matched any token ending in that character. Both commands now ask `entries_named`, which matches the whole name or the whole last four characters, and `one_entry_named` refuses an ambiguous selector naming what else it matched. Tests were checked red: removing `.mode(0o600)` reports `mode was 644`, and restoring `ends_with` makes a one-character selector match. |
| A20 | A route that touches a stored asset or a served file asks the same scope question as the JSON routes, and the question is a function so it can be asserted. | Four defects on the serving surface shared one cause: the decision about who may do what lived inside the request handler, where it could only be observed through a socket. LFS fell through to `_ => None`, which the matcher reads as no credential required, so a token-protected server served every stored asset and answered every lock request anonymously; it is now `/info/lfs/` requiring Write. `POST /v1/bundle` checked the role and not the grant, so a token scoped to one branch could push to any other, and the check now runs before the bundle is decoded so a refused push writes nothing. An empty content entry in `POST /v1/changeset` is the signal to read bytes off disk and the path came from the request body, so a client could name `/etc/passwd`, have it stored as an object and read it back through the file routes; a tree path is relative with no climbing component, and anything else is refused before a read. `route()` ended its auth chain in `Box::leak`, which put the decoded credential in the process heap on every authenticated request for the life of the process. `ApplyError` had no `Display`, so the sentence a `Rejected` carries was unreadable. The LFS test was first written against a status of 400 or more and passed with the arm deleted, because a 404 also satisfies that; it now asks `required_role` directly, and deleting the arm reports `left: None, right: Some(Write)`. |
| A21 | A ref that arrives in a push body is a name only if it could only name a ref, and the pushed paths are checked against the token's path scope before the push is called applied. | The server builds `refs/heads/<name>` from the request body and `Path::join` does not sanitise, so a name of `../../../etc/passwd` resolved outside the scratch repository and an absolute name discarded the prefix outright: an authenticated push could create or overwrite any file the server process can write. `is_ref_name` applies git's own rules and runs at the parse site, so the refusal names the offending ref and nothing is written first; the write site checks again, because that is the line that would actually escape and a second caller could appear. Separately the pushed files were never checked against the token's path scope: receive-pack asked `permits_branch` and stopped, so a token allowed to write `docs/**` could push any file on any branch it could name. The paths exist only after the import, so the check lands there and rolls the branch back the way a refused branch is rolled back, keeping the `ng` line honest. Tests were checked red: removing the parse-site guard makes a climbing ref accepted. |
| A22 | Absent, empty and changed are three states, and a merge answer that needs to tell them apart keeps them apart. | `merge_branch` read every path through `Option<Hash>` and turned `None` into `String::new()`, so a file one side deleted was indistinguishable from a file one side replaced with nothing. A merge of a deletion against an untouched file produced an empty file and reported clean; the tree kept the path, now pointing at the object for `""`, whose hash is the empty-string digest. The three sides are kept as `Option<String>` and resolved before the three-way merge: a deletion against an unchanged file is a deletion, a deletion against a changed file is a conflict, and anything else falls through. `cherry_pick` already asked the question correctly by looking at the hash; this is the same question asked of the merge. `stash::apply_hunk` had the mirror of it: the span it drained was the hunk's own length, but a hunk is recorded as the lines it *added*, so a pure insertion - no base lines at all - deleted as many unrelated lines as it inserted, and `a,b,c` plus a stashed `x,y` popped back as `a,x,y`. An insertion removes nothing, and the hunk entry does not carry what it replaced, so nothing is drained. Tests were checked red: restoring the conflation leaves the deleted path in the tree as `e3b0c442...`, and restoring the length-based span yields `a,x,y`. |
| A23 | A graph walk that produces an order must produce a topological one, and a lookup that cannot fail must not be written as if it can. | `git_bridge` imported commits in reversed depth-first preorder, which is not a topological order once two branches share an ancestor: the walk from a merge M with parents B and C is `M, C, A, B` and its reversal is `B, A, C, M`, so B asked for A before A existed. The parent was written as NULL with nothing reported, so a merge history imported with its ancestry silently linearised. The order is post-order now (`place_parents_first`), parents before children across all branches at once, and a parent missing from the map is an error rather than a NULL: the miss can only mean the ordering broke, and writing NULL is what made a broken import look successful. |
| A24 | A step that has to happen before a commit happens in one function that every commit path calls. | The secret scanner, both hooks, the undo record and the audit line existed on the text form of `changeset commit` only. `--json`, `apply`, `commit-all` and `brief --fix` called `commit_one` directly, so the form agents use was the one without a security gate. The five steps are lifted into `commit_checked`, and a test reads the source to assert no other function in the file calls `commit_one`; the compiler cannot tell the two apart, and four separate call sites is evidence that a fifth will be added later. |
| A25 | A path from data is checked against the root it must stay under, on the side that writes, not only where it is decoded. | `Bundle::decode` refused an unsafe path when it parsed one, and `restore_from_snapshot` checked only for `..`. `Path::join` with an absolute value discards the base, so `/etc/cron.d/x` passed that check and was written outside the repository with the bundle's content, and the same `root.join(path)` plus `fs::write` sat in `repo::materialise` and `repo::restore_worktree`, which `pull` and `clone` reach. Decoding is one door; the writers are the other three. All of them go through `target_inside`, which asks `support::paths::is_repo_relative`, and the deletion loops ask it too because a path the tree no longer names still came from the tree. |
| A26 | A hash names bytes, so every place that computes one from a file on disk hashes the bytes and not the result of decoding them. | Two spellings of the same question drifted apart. `store::cache` hashed binary files with `hash_bytes` and text with `hash_content`, but the readers that recompute a hash to compare against a recorded one - `brief`, `pending_out_of_date`, `fsck --worktree` - wrote `hash_content(&String::from_utf8_lossy(&bytes))`. For valid UTF-8 the two agree, which is why it went unnoticed; for any other byte they differ, and every binary file in a pending snapshot was therefore always stale, never covered, and dropped by `brief --fix` while an image was reported as differing from the head it matched. The same lossy form also made importing destructive: `git_bridge` stored every blob through `put_object(&String::from_utf8_lossy(..))`, so each invalid byte became U+FFFD and the object kept was not the file - a 20 byte PNG imported as 34. And because the parent-tree hash was lossy in the same way, the round trip compared equal and hid it. A lossy conversion is only ever a display decision. |
| A27 | When a function refuses to run, it must be observable; a failure path that returns void and prints nothing is a silent data loss. | `audit::record` opened the log with `if let Ok(mut f) = ..open(..)` and no `else`. A log that could not be opened - directory gone, permissions changed, disk full - dropped every event with nothing printed and nothing returned, so an operator reading the file saw a complete-looking history that had silently stopped. The whole value of an audit log is that it is complete, which makes a missing write the one failure it may not report by omission. Both the open and the write are reported now, and the test captures stderr from a child process, because a test cannot read its own. |
| A28 | A plaintext copy of the store may not sit anywhere another user can enter, and the sidecars count as part of the copy. | The remote backup wrote the whole repository - every object, every unhashed token, the entire history - as a plain database in `std::env::temp_dir()`. `/tmp` is 1777 and `Connection::open` creates its file with the default umask, so it was world-readable for the length of the upload, and SQLite's `-wal` and `-shm` landed beside it under the same permissions. The copy now lives in a directory of its own created 0700, which covers all three files, and the directory is removed after the read and before the upload. The mode is asserted without a network call, because it is a property of the creation and not of the transfer. |
| A29 | A retention policy may only delete what it created. A prefix is a shared namespace, not a claim of ownership. | `prune` sorted whatever `list_keys(prefix)` returned and deleted the oldest `len - keep`, so a bucket holding a log archive or another tool's snapshots under the same prefix lost them and the count called them backups. Deleting data that was never yours is not a retention policy. Candidates are now keys matching the exact shape `push` writes (`gesta-<19 char stamp>.bak`), `keep == 0` is refused rather than obeyed since it is the one value that would delete every backup including the one just uploaded, and the decision is its own function because the first test asked the shape predicate directly and passed with the filter removed from `prune`. |
| A30 | A format must be able to represent its own inputs, and the one that cannot is found by round-tripping the values people actually store, not the ones that are easy to type. | The secret store was `key = value` with no escaping and with `trim()` on both sides. A value with a newline in it - a PEM block, which is the reason the feature exists - became two lines and split the entry in half; a value with a leading or trailing space lost it, and a token with a trailing space is invisible in `secret list` and wrong in a request. Version 2 escapes `\\`, newline, carriage return and `=`, writes no spaces around the separator, and marks itself with a first line. A store with no marker is a version 1 file and is still read with the old trimming, because refusing it would strand every credential already stored. |
| A31 | A diagnostic must never quote the thing it is protecting. | The parse error for a malformed store line printed the line, and the line had just been decrypted, so the one message a broken store could give was the secret it held. The message now names the line number and nothing else. This is a rule about the error, not about trimming the log: a credential never has a safe quoted form. |
| A32 | Trailing data is an error. A format that ignores what it does not understand cannot tell a valid file from a corrupted one. | `decode` split the sealed text on whitespace and read five fields, never looking at a sixth, so anything appended to the file after the ciphertext was accepted as part of a store that verified. The ciphertext is hex and the fields are fixed, so a sixth token is not padding and not a field from a future version: it is corruption or an append, and either way the file is not what it claims. The backup format had the same shape, and so did the hunk header that read `rsplitn(4)` and silently took the wrong four. |
| A33 | Refuse a name that cannot be typed back, not only a name the format cannot store. | Escaping fixed the file. The interface around it has a second condition: `secret list` prints names and `secret get` takes one, so a name holding a control character produces an entry nobody can read - it is stored, `list` shows a broken line, and `get` cannot name it. `put` now refuses control characters and empty names. `=` stays allowed because the format escapes it and `s3.access_key` is what people type. |
| A34 | A guarantee that is described and not implemented is worse than a smaller one that is, because the next person reads the comment instead of the code. | The audit header said lines were appended under a lock and gave that as the reason the log was safe. No lock existed. None is needed - one `write_all` to an `O_APPEND` descriptor is one `write`, and the line is far below `PIPE_BUF`, so the kernel does not interleave it - but the wrong reason was load-bearing in the sense that anyone auditing the file would have checked for a lock and found the comment. The header now states the real mechanism and what it does not give (no atomicity across several lines), and a test reads the header and fails if the old claim returns. |
| A35 | A field documented as not holding a secret must not hold one, even when nothing prints it yet. | `Finding.preview` was `truncate(line, 160)` and its doc said a report is read by a person and a log is not a place to put a secret. Truncation removes nothing: a short line like `password = "hunter2"` fits whole, so the field held the credential while claiming not to. No caller printed it, which is exactly why it was latent - the first `--verbose`, JSON field or debug log would have leaked the thing the field exists to catch. The secret in the line is now replaced by its redaction before the length is considered. |
| A36 | A counter nobody reads is not a record. If the design says a loss is reported, the report has to travel with the data. | The audit forwarder counted dropped events in `Counters.dropped` and nothing read the counter outside its own test, while the module header promised the count "goes into the next line that is delivered". A collector outage therefore lost events with a gap that appeared nowhere, and a history that stops without a mark looks complete. The count now rides on the next delivered line, a failed delivery puts it back to ride again, and the test drives a real collector that fails once to read the bytes on the wire. |
| A37 | A check that can be switched off by a file that arrives with a clone must say when it is off. | `.secret-allowlist` is committed with the project, so a repository listing every rule id disables the commit-time secret scanner for everyone who works in it. Nothing about that change looks like an act - it is a text file in a diff - and the refusal that would have caught a real key simply never fires. The scan now prints how many rules are off on every run, and says plainly that the scanner is off when it is all of them. A check silently not running is worse than one that is absent, because the absent one is visible. |
| A38 | Nothing may be destroyed before its replacement exists and is verified. A backup or a restore is the last thing that may delete first. | `backup` removed `dest` before copying and `restore` deleted the live store's `-wal` and `-shm` before attempting the install. Both delete first, in the two functions whose entire purpose is surviving a failure: a copy that failed left no backup at that path, not even the previous good one, and a failed install brought the database back without its WAL, so the store opened and was silently missing its last commits - measured at 506 KB of WAL in one fixture - while the error said the repository had been "put back as it was". The backup is now built in a sibling `gesta-staging` file and renamed over the destination after it verifies; the sidecars are parked beside the copy that was moved aside and returned with it, and when one cannot be returned the message says the rollback is not exact instead of claiming it is. |
| A39 | When a failure cannot be forced portably, the test asserts the property that makes the failure safe, not a simulation of the failure. | For #82 the attempt to force an install failure failed four ways: permissions do not bind because the tests run as root, `CREATE TABLE` is always `IF NOT EXISTS` so `init_schema` does not fail, a directory in the database's place is moved away by the rename that precedes the copy, and a malformed backup is refused by `verify` before the live store is touched - the first version of the test therefore passed with the bug re-inserted, because it never reached the rollback. Deleting a sidecar is what made the failure unsafe, so that is what the test reads: the source must not contain a removal of a live sidecar, and a successful restore must park the old sidecars and leave none behind. A test that cannot fail on the wrong code is not a test, and one that pretends to force a failure it cannot force is worse, because it passes for the wrong reason. |
| A40 | A row's own flag is the evidence, not the absence of a file beside it. | Fixing #95 by treating `sidecar::read` returning `None` as "the sidecar is gone" refused every object in the repository: `None` is also the ordinary answer for every inline object on a file-backed store, so nine tests across pack, gitserver, http and git_bridge failed with `no group was formed`. The `sidecar` column on the row is the only thing that says where the body was meant to live. Absence of a file is not absence of data; the row is the claim and the file is the medium. |
| A41 | A test that reads a socket once is reading a race, not a message. | The #73 test failed 2 runs in 3, then 3 in 3 under `llvm-cov`. Two causes, both the test's: `read` on a socket returns whatever has arrived, which is often the header without the body, and the test then asserted on a truncated request; and it assumed the second request was the one carrying the gap note, when the queue held 4096 events and the note rides whichever line is delivered next. The collector now reads until `Content-Length` is satisfied and keeps serving until it has seen the note, and the test looks for the note instead of predicting its position. A timing-shaped assumption in a test is the same mistake as a timing-shaped gate step. |
| A42 | A proof-of-fix that passes once has not been run. | #73 was reported done on a single green run of a test that was racy. The rerun showed it failing 2 in 3, and the coverage step in CI made it fail 3 in 3 because the instrumented binary is slower to reach the write. The rule this leaves: a test that involves a thread, a socket or a clock is run repeatedly - five times is the cheap version - before the fix is called done, and the red proof is run repeatedly too, because a red that only shows once may be the same race pointing the other way. |
| A43 | A multi-step change that describes itself as undoable must be one transaction, including its log row. | `rewrite_authors` selected, updated row by row and only then called `ops::record`, with no transaction anywhere. Its own comment says the log row is there so the rewrite is not "the one mutation with no way back"; a kill mid-loop left a branch partly anonymised and no row, so there was nothing to step back over and no record that anything had happened. Measured with a trigger that refuses the third update: 1 of 3 changesets rewritten, 0 log rows. The rule generalises: if the last step is the record, the record is inside the same transaction as the work. |
| A44 | Deferred is not a lock, and a nested BEGIN is not a nested transaction. | Two facts decided the shape of three fixes. `unchecked_transaction` is DEFERRED, so two connections can both read `MAX(id)` under a shared lock and only then both try to write, which SQLite answers with `database is locked` rather than making one wait: 8 threads x 5 records failed on every thread until `BEGIN IMMEDIATE` took the write lock before the read. And `set_branch_head` is called both with a bare connection and with a caller's open transaction, so a second BEGIN would error: it uses SAVEPOINT, which nests in both cases and rolls the tree back with the head. |
| A45 | Prove atomicity by failing the middle, not by succeeding at the end. | A test that only shows the happy path passing says nothing about whether the steps are one unit. Each of #85, #86 and #96 is proved by making a later step fail and asserting the earlier ones did not stick: a trigger refuses the third UPDATE (`1 of 3` rewritten without the fix), a trigger refuses the tree insert (`head is cs2, was cs1`), and eight threads record at once (`DatabaseBusy` without IMMEDIATE). The obstacle is a data-level failure because the container runs as root, where a permission trick fails nothing. |
| A46 | A recursion over stored data needs a bound that survives re-entry, and the test must show the crash. | The delta walk capped each query at 16 links but finished a longer chain by calling itself with no counter, so a two-link cycle in `deltas` recursed until the stack overflowed. The existing test covered `delta_depth` only, which is why the reader kept the defect. Two rules follow: a bound that a recursive call can reset is not a bound, and the test for it must run where a regression reports a failure - a stack overflow cannot be caught, so the test runs on a large stack and the crash proof runs on a default one, where it prints `fatal runtime error: stack overflow, aborting`. |
| A47 | Skipping a line a format cannot read is how a parser turns a problem into a deletion. | The snapshot encoding wrote branch names raw into tab-separated lines and `decode` dropped anything it did not recognise. `restore` deletes every branch the snapshot does not name, so a branch called `$'a\tb'` - legal, unvalidated, reachable from a shell - was deleted by the undo the user asked for to get their work back. Both halves had to change: the format escapes (V2), and an unreadable line or a missing current branch is an error. A format is not safe because the values are expected to be plain; it is safe because it carries whatever the values are. |
| A48 | Input from outside the process gets a depth bound before it gets anything else. | A few hundred kilobytes of `[[[[` overflowed the stack in the JSON parser and aborted the process. `MAX_BODY` is 512 MiB, so size is no defence, and the MCP path needs no token at all - only a client that can write to stdin. The cap is 512 levels, which is far past any shape this program writes and comfortably inside a default stack. Making the parser refuse is the point: an error the caller can report beats a process that is gone. |
| A49 | A cap that is not in the way is not a cap, and the test has to be where the bytes are counted. | `search_worktree` read every admitted file whole, with no limit, and copied each one again through `from_utf8_lossy(..).to_string()`. The fix names an oversized file in the error rather than skipping it, because skipping answers "no match" about a file that was never read. The first version of the test went through `read` in the audit log and asserted on the returned entries; it stayed green with the whole-file read restored, because the limit trims the output either way. The measurement had to move to `tail_text`, which is the function that decides how many bytes are read - the caller cannot see the difference, and that is exactly why testing it there proves nothing. |
| A50 | A log with no bound is a disk-filling problem, and a bound needs a declared number. | Nothing in the tree rotated `audit.log`: on a busy server it grew forever, and `read` had to load all of it. One generation is kept, at 32 MiB, which is roughly 300k refusals - far more history than an operator reads. A failed rotation is reported and then ignored, while a failed write is reported as the serious thing it is: a missing event is a hole in the record, a missed rotation is a large file. The two errors are not the same size and the same function treats them differently on purpose. |
| A51 | A promise in a doc comment is a requirement, and a test has to hold it there. | `verify` said it ran "the same integrity questions `fsck` runs" and asked two of five. The check that mattered was the one it skipped: a backup whose `changeset_files` rows name objects it does not hold passes `PRAGMA integrity_check` and is still unusable, and `restore` has already moved the live store aside by the time anything notices. The pure part of `fsck` is now `store::integrity_problems`, called by both. Making it strict immediately failed an existing test, correctly - that fixture gave a branch a head with a bare INSERT, so the backup carried the exact staleness `fsck` reports. A promise that nothing tests is a comment; a promise with a test is a requirement. |
| A52 | Encode for the bytes, not for the look. | The sealed backup hex-encoded its ciphertext, which doubled the file for no reader's benefit - `unseal` already handled bytes - and the shape held four copies of the repository at once: the plaintext, a `to_vec` of it, the hex string at twice that, and the output holding all of it again. Measured 2.00x over the plaintext, now under 1.05x, and a 2 GiB store no longer wants 12 GiB of RAM to upload. The readable header lines stay hex because they are 40 bytes and useful in a `head`; the body is bytes. Old backups still open: the reader accepts both layouts, because a backup from last week is exactly the file somebody needs today. |
| A53 | Unsaid and unset are different answers, and a three-state field is cheaper than the bug. | `!eol` fell through `_ => continue`, so a file written `*.txt !eol` to opt out of a broad `eol=crlf` kept the CRLF checkout, silently (#92). My first fix set `eol = None` on `!eol`, which is exactly what a rule that says nothing about line endings also stores - so the broad rule still won as "the last rule that said something" and the test caught it (`!eol` must clear the CRLF checkout, got Some(Crlf)). `Rule.eol` is now `EolRule::{Unsaid, Set, Unset}`. Where a field has to distinguish not-mentioned from cleared, an `Option` is one state short. |
| A54 | A rule that does nothing must not look like a rule that worked. | The same catch-all silently dropped every attribute this build does not implement, so a typo and an unimplemented token both produced a line that parsed and had no effect. They are collected in `Rules.unknown` and printed by `attributes why`, in both the text and JSON forms. Collected rather than warned from `parse`, because parsing runs on every commit and must not write to stderr; naming them where a person asks is the whole difference between "your `!eol` is honoured" and "it was ignored". |
| A55 | `read_to_end` is an unbounded allocation driven by whoever wrote the input. | Three read paths inflated with no ceiling: object rows, text rows, and pack entries. zlib reaches about 1032:1, so an 8 KiB body became 8 MiB in the test and a 4 MiB one would become 4 GiB - allocated before anything looks at the result (#101, #156). All four call sites now go through `store::inflate_capped`, which reads at most one byte past the cap: a stream that ends exactly at the cap is accepted, one byte more is refused. The ceiling is 1 GiB, far above any file this store should hold. When a read loop has no limit, the limit is being chosen by the input. |
| A56 | When a gate step is measuring the host, replace it with a count. | `write-flat` timed `changeset commit` at 200 and 2000 files and asserted the ratio stayed under 2.0. It failed about one run in three, and raising the samples to seven with a trimmed median and then to nine with a minimum did not fix it: a direct probe measured 36 ms and 148 ms for the identical size on consecutive runs, and 184 ms and 146 ms for the large one. The quantity was never separable on a shared machine. The claim - the cost of a write follows the change, not the tree - is a count: `repo::tests::committing_one_edit_...` counts the statements a one-file commit runs at 20 and 400 files, asserts equality and a ceiling of 60, and measured 34 at both. The gate step is deleted, not loosened: two checks of one property means the flaky one still fails. |
| A57 | A scope check has to be in the handler, and the test has to call the handler. | Two HTTP routes each enforced one dimension of the same grant and not the other: `POST /v1/changeset` checked every path and never the branch, so a token scoped to `main` could commit to `release` (#155); `GET /v1/file` checked nothing, so a `docs/**` token could read any file (#159). Worse, the comment in the push route said the JSON route "has always checked" the branch, which made the gap look covered. My first test for #159 asserted `!g.permits("src/secret.rs")` and passed with the fix removed, because it tested `permits` and not the handler - which is why the GET body was extracted into `read_file_at`, so a test can call it and see 403. Removing the check now reads `the handler returned 200`. |
| A58 | A side effect found while reading is a second unit of work only if it has its own claim. | While fixing #155 the comment at the push route turned out to be wrong about the JSON route, and #159 turned out to be the same missing call on the read side. They went in one commit because they are one sentence in `docs/credentials.md` enforced in two places. The count benchmark change that was in flight stayed separate, even though both were in the tree at once - one file at a time, `git stash push` for the other. |
| A59 | The fix has to be at the same layer as the promise, and `write_private` does not promise what a temp file needs. | `pull` wrote the whole unsealed repository with `fs::write` to `gesta-pull-{pid}-{unix_now}.db` (#193): 0644 under the usual umask, a name guessable from outside the process, and a file left behind on a kill. The name is now a pid plus 8 random bytes and the write goes through `private_file::write_private`, which sets 0600 before the content lands. What `write_private` does *not* do is refuse an existing path - it opens with `create(true)` and `truncate(true)` on purpose, because `token rotate` rewrites a file by design. So the symlink defence is the name, not `O_EXCL`, and I only found that out by writing a test that expected the refusal and watching it fail. A helper's guarantees are in its body, not in its name. |
| A60 | A test that has to guess the state of `/tmp` is testing `/tmp`. | My first third test for #193 counted `gesta-pull-*` files in the system temp directory before and after a call and asserted the difference was one. It read 4 against 1: other tests' leftovers, plus this suite's own parallel writers. The property - the caller removes the file on every path out - is real but belongs to `pull`'s control flow, not to a function that cannot see it. Deleted rather than made to pass with a wider tolerance, because a tolerance here would hide a leak instead of reporting one. |
| A61 | Measure the write and the open apart, or the count blames the wrong half. | The count test for "the cost of a commit stays flat as the history grows" first read 109 statements after 10 changesets and 105 after 300 - *fewer* statements for *more* history. That shape is a one-off, not a walk, and the one-off was `migrate`: it runs a fixed DDL body only when `user_version` is behind, so whether it ran depended on which store the fixture built. Counting the open and the write in one number mixed a constant into a claim about a slope. Split, the measurement is 59 and 59 for the write, 2 and 2 for the open. |
| A62 | A fixture that skips the stamp measures a store nobody has. | The test's own setup called `init_schema` and committed, which leaves `user_version` at 0 - only `migrate` stamps it. Every reopen then paid the whole DDL body: 46 statements instead of 2, a factor of 23, on a store the CLI would have skipped. Removing the one `migrate` call from setup reproduces it, which is how the test proves its own ceiling has teeth. A fixture is a claim about the state a real command produces; when it builds that state by hand it has to build all of it. |
| A63 | Before deleting a timer, measure the spread - and do not leave a step that cannot fail. | The `scale` step failed one run in three on `write 300 files 38.7 ms, 3000 files 135.6 ms, 3.51x`, and the SQL count for the same tree sizes was 34 and 34. That is enough to know it is not a query, and not enough to know it is noise - a real I/O cost would look identical. A probe of nine writes per size over two rounds settled it: min 12.2 vs 14.0 ms and then 18.1 vs 17.6, with single samples reaching 144 and 157 ms. An 8 to 12x spread inside one size means a burst lasting the sampling window moves the minimum, which is exactly the failing shape. The assertion is gone and the duration is still computed and shown in the detail, because a person reading a later failure should see it. My first attempt kept it as `record(..., True, ...)` with an "informational" label - an always-passing step is a lie in the tally, not a check. |
| A64 | A credential never goes where a copy goes. | `remotes.token` held a remote's token in clear, and `.gesta/` is exactly what `backup` copies and what a person hands to a colleague. So `remote add --token` wrote a key into every copy of the repository while `docs/credentials.md` promised the opposite on the line above. The fix is not "write it more carefully" - the database is the wrong place for a credential, whatever the encoding, because the file's whole purpose is to travel. |
| A65 | When a secret needs a passphrase, the environment is the path that has none. | I first proposed refusing `remote add --token` without a passphrase. That breaks every CI job, and for no gain: `GESTA_REMOTE_TOKEN_<NAME>` carries the token for the length of one push and leaves nothing behind. The store stays first for a machine a person works on; the variable is second and exists for the case the store cannot serve. Putting the environment first in code follows from putting it first in the reasoning - a CI job has no passphrase, so it must not need one. |
| A66 | Do not trust a probe whose process exited. | I checked whether clearing a token actually removed its bytes using the `sqlite3` shell, read 0, and wrote a comment saying `VACUUM` was unnecessary. The unit test said otherwise: in WAL mode the NULL goes to the `-wal` and the old record stays in the main file. Closing a connection checkpoints, so the shell had done work the real command had not. The measurement has to run through the same connection the product uses, or it measures the probe. |
| A67 | One defect can have two doors; close the one the tests use second. | `remote add --token` was fixed to keep the token out of the database, and the gate went red on three suites at once: e2e, http auth and tls. The cause was not the fix - it was `remote clone --token`, which wrote the same credential to the same column, so a cloned repository had a token that nothing read. I had searched for `remotes.token` writes and found only the one in `add`; the clone path builds its row with a different statement shape and my grep matched neither. Fixing the site a bug report names is half the work: the other half is asking what else writes that place, and a bench that exercises the other door is the only thing that proves it. |
| A68 | A test that only reads the end state cannot see a window. | The first test for #161 asserted that a generated signing key ends at mode 0600, and it passed against the old code - `fs::write` then `set_permissions(0600)` also ends at 0600. A gap between two calls is invisible from after the second one, which is exactly what makes it a gap. The test that carries the claim has to observe the property that removes it: `create_new` with mode 0600 makes existence and privacy one syscall, so sixteen racing threads produce one success. Measured 4, 7 and 4 of 16 on the old shape, 1 with `create_new`, and the difference is the defect. Keep the end-state assertion if it reads well, but label it as the weaker check it is. |
| A69 | A helper left with one caller - its own test - is dead code with a suite guarding it. | Removing the two `tighten` call sites left the function reachable only from the test named after it, and the suite stayed green, which looks like health and is the opposite. The function exists to serve "write a credential, then narrow its mode" - the pattern that was the bug - so keeping it means the next person fixing a similar thing finds a helper that appears sanctioned and reaches for it. Delete the function and its test in the same change as the last caller. |
| A70 | A privilege asserted by the caller is not a privilege. | `/info/lfs/locks/unlock` took `force` from the request body and compared the caller against a name from an unverified header. Either half alone is a hole; together they meant a stranger could release a lock while claiming to be the holder, and the audit line would name the victim. `force` now requires an authenticated grant, which is the only thing on that surface that cannot be typed by the caller. |
| A71 | A scope is only a scope on the routes that read it. | `POST /v1/bundle` checked the branch and never a path, so a token issued for `docs/**` rewrote `src/main.rs` through the route with the most power - while two sibling routes refused the same file. An operator reading `token list` would believe the limit held. Enumerate the routes a scope has to be enforced on, and treat a missing one as the defect rather than an omission: the token's promise is the product. |
| A72 | A red that names a different defect is not evidence. | The bundle test's first red run failed with "no such branch: main" - the fixture had no branch, so the push never reached the scope check. That reads as a passing red proof if only the word FAILED is seen. Removing the check while leaving the fixture able to accept a push produced the real message. When the red does not name the thing being fixed, the test is measuring something else. |
| A73 | Guarding a check that has nothing behind it is a regression, not security. | My first fix for #153 refused `force` whenever no grant was present. On a server with tokens that is right; on a server with auth off it is the normal single-user way to release a stale lock, and `bench/lfs_locks.py` went 12/12 to 10/12 with `http=403`. The distinction is not "requires a credential" but "a server that verifies one does not accept an unverified claim, and a server that verifies nothing has no claim to reject". Branch on `auth.required`, not on the absence of a grant - the bench existed and said so in one run. |
| A74 | One field cannot answer two questions with different clocks. | `Counters.dropped` was both "what an operator has lost" (read by `stats()`, asserted by the test) and "what the next gap note owes" (read and cleared by the consumer before every post). The consumer cleared it, so `stats()` reported 0 for events that were gone: the number whose whole job was to make the loss visible said nothing was lost. Split into `dropped` (owed, lends itself out) and `dropped_total` (cumulative, never cleared). When two readers want different periods, that is two fields, not one field read at two times. |
| A75 | A red that only appears on a slower build is measuring the schedule. | The assertion `stats().2 == dropped` failed on every `cargo llvm-cov` run and passed 20 of 20 plain `cargo test` runs against the same buggy code - the consumer had not yet taken a line in the fast build, so the lending counter was still holding the number. The test was passing because of how fast it was, not because the code was right. Waiting for the consumer to take one line first made the same revert fail 12 of 12. Before believing a red, run it against the *buggy* code: a test that survives the revert proves nothing, however red it looked under one build. |
| A76 | When a parameter would take a function past the argument limit, name the pair it belongs to. | Adding `root` to `changeset_from_content` made it eight arguments and clippy stopped at seven. The lazy answers are `#[allow]` or a boolean; the honest one is that the database and the root are the same thing - a repository - and every function that needs both was passing one and forgetting the other, which is how the file came to be read against the process's cwd. `Repo<'a> { conn, root }` is seven arguments, [Copy], and it makes the second half impossible to omit. The limit is a prompt to find the missing concept, not an obstacle to route around. |
| A77 | A symbolic link stores a target name, never the target's contents. | Following metadata dropped directory and dangling links (1 of 3 entries, or 512 of 514 on the parallel path) and reading a file link copied outside content into history. Use link metadata, mode `120000`, and raw target bytes without EOL normalization. Unix regular-file reads use `O_NOFOLLOW` to refuse a final-component swap. Regression tests cover both stat paths, changeset object bytes, non-UTF-8 targets, and concurrent link replacement; this does not claim descriptor-relative protection against ancestor-directory swaps. |
| A78 | CI passes only when every required gate check ran and passed. | The workflow converted exits 3, 17 and 127 to success while handling only 1 and 2 as failures. A regression bench runs the workflow's actual Gate shell with six explicit exit-code test doubles: 0 alone may pass. CI now propagates the gate status and installs rustfmt and a checksum-verified OSV scanner rather than tolerating missing checks. |
| A79 | A varint must fit both its bit count and its final payload. | #99 accepted overlong entry headers and overflowing offset distances in release mode; four new refusal tests failed while two boundary/truncation tests passed. Check payload bits before shifting into usize and use checked addition and multiplication for OFS_DELTA distances. Delta-size decoding needs the same final-payload check: a shift below the word width can still discard high bits. Six regression tests now pass in debug and release, including maximum representable values and truncated headers. |
| A80 | Garbage collection must close reachability over storage dependencies before deleting anything. | #103 removed a snapshot-only object and both bases of a live two-link delta chain. Two regression tests reproduced those deletions. Seed the live set from shallow snapshots, then walk only live delta edges to a fixed point; a visited set bounds corrupt cycles and dead chains remain collectible. Five GC tests verify preservation, collection, repeated runs and cycle termination. Physical sidecar and group reclamation remains tracked separately in #100. |
| A81 | Reclaim external storage before forgetting its unreachable object, and drop groups only when empty. | #100 left a 4 MiB dead sidecar and an empty group blob behind; three regression tests failed on the previous GC. Remove unreachable sidecars, tolerate missing files, propagate other removal errors and keep rows retryable. Hold an immediate writer transaction across reachability and deletion. Empty groups are deleted before VACUUM; partially live groups retain their stream and offsets, explicitly documented rather than claimed as compacted. |
| A82 | Validate an object name before slicing it or constructing its filesystem path. | #108 panicked on an empty object name in the new regression test. Require the repository format's exact hex width and ASCII hexadecimal bytes at the shared object-path boundary, propagating errors through both callers. Malformed short, Unicode, non-hex and path-shaped names are refused for SHA-1 and SHA-256; valid objects still round-trip in both formats. |
| A83 | Prune a cache by path membership, never by equal row counts. | #106's focused regression retained a stale path when the cache and live set each held two paths. Remove the count shortcut and use the existing temporary-set DELETE on every pruning pass. Tests preserve live binary rows, clear the live set between calls and tolerate repeated empty scans. The ordinary remove-plus-add scan already pruned correctly because new rows are written first; an integration test preserves that behavior without claiming it was reproduced as a production failure. |
| A84 | Map query columns to their declared types before exposing them through a tool. | #160's MCP call failed with an integer-to-string conversion at column 1 whenever blame rows existed. Read end_line as an integer and changeset and author from columns 2 and 3, preserving the existing line field. JSON-RPC tests check two ranges in order, their end lines, changeset IDs and authors, path filtering, and the unchanged missing-data refusal. |
| A85 | Never byte-slice unvalidated transport metadata at a UTF-8 boundary. | #168 and #170 both panicked with a multi-byte character crossing byte 16 in the new regression tests. Expiry parsing now uses a checked slice; malformed values retain the existing unparseable-value policy. Key archival requires nonempty ASCII hexadecimal text before deriving its filename, refusing Unicode and path-shaped names without moving the source key. Existing valid expiry and key-archive tests preserve compatibility. |
| A86 | A failed safety query must remain an error, not a permissive default. | #109 turned a failed delta-depth query into depth zero, allowing callers to treat an unknown chain as a whole object. A regression returned zero after the delta table was removed. Propagate the SQLite error through the existing Result; valid missing objects still have depth zero and the existing chain-count test still passes. |
| A87 | Revision prefixes name literal characters, not SQL patterns. | #110 resolved a nonexistent underscore prefix to another changeset and reported false ambiguity for a literal underscore. Escape the escape character, percent and underscore before adding the one intended trailing wildcard. Preserve ordinary prefix case handling, Unicode text, abbreviated Git commits and refusal of genuinely ambiguous prefixes. |
| A88 | Bytes read with the headers are part of the body. | A chunked push over 1 MB answered `400 chunk size ... is not hexadecimal` because the buffered request path built its reader on the socket alone and dropped `buf[head_end..]`, while the streamed route seventy lines above had chained those bytes since it was written. Two readers for one protocol drift apart, so the regression test feeds headers and the first chunk through one Cursor: it fails with `chunked body ended before its terminating chunk` before the fix and passes after. |

## Install and delivery

| # | Decision | Reason |
|---|---|---|
| I1 | Install is one command, and a prebuilt binary is tried before asking for a toolchain. | The machine that most needs an installer is the one without the compiler. |
| I2 | The Windows installer targets PowerShell 5.1 and writes the user PATH. | Every Windows 10 and 11 machine has 5.1. Elevation is why installs get abandoned. |
| I3 | No releases, no tags. | The project ships from the branch. A version number in the manifest tracks the interface, not a packaged artifact. |

## How a number gets here

Every figure in this document carries what it takes to judge it: the command that produced it,
the spread, and whether it can be reproduced. A number without those three is a claim, and a
claim in a decision table is worse than a blank, because it gets quoted.

Three rules came out of getting this wrong repeatedly:

- **Measure the thing, not something near it.** Four attempts at measuring the tree rebuild each
  timed a different operation: disk writes, a growing table, a conflict, a branch switch. Each
  produced a plausible curve.
- **Hold one variable.** At 500 files, `land` took 29, 20 and 30 ms with 5, 50 and 200 changesets
  of history. That settled in one run what four rounds of reasoning had not: the cost follows the
  files, not the length of the history.
- **Say when a number is old.** The 2 ms for rebuilding the tree in C4 has not been reproduced and
  is marked as such. It may well be right; nobody has shown it.

## Mistakes kept on the record

These cost more time than the decisions above, so they stay written down.

| # | What happened | What it taught |
|---|---|---|
| M1 | A fixture set `parent = NULL`, so the incremental tree path was never exercised by any test. | A test that does not walk the code path it names proves nothing. |
| M2 | `commit_one` re-parented the changeset before calling `set_branch_head`, so the condition that enables the incremental path was always false. | The bug was in the order of two lines, and every test passed. |
| M3 | Two merge "fixes" were wrong before the third was right. | Compute the hunk positions by hand before changing merge logic. A few lines of Python settled in a minute what two rounds of guessing did not. |
| M4 | Four tests shared one temporary directory because the name used the process id. | A fixture that collides across threads produces failures that look like product defects. |
| M5 | An investigation blamed a traversal and a diff function for missing files; both were innocent. | Check the fixture before believing the diagnosis. `status --json` on a clean fixture settled it in one call. |
| M6 | `--branch main` was used with `cargo install --git`, which fails because the remote has no such tracking ref. | Run the installer from the published URL, not from a checkout. Three defects only appeared that way. |
| M7 | `bench/scale.py` kept the first binary it copied to `/tmp` and reused it on every later run. | A benchmark that reuses a stale copy measures the previous build and reports it as the current one. The copy is refreshed every run now, and the numbers above are from a correct run. |
| M8 | Timing the binary in place added about 16 ms per run, because it lives on a bind mount. | Read an executable from the container's own disk before timing it. The mount cost was larger than the work being measured, and it looked exactly like slow code. |
| M9 | The benchmark printed one median per size, and ten runs of the same commit on this machine ranged from 29 ms to 50 ms. | Report the spread beside the number. A single figure from a 70 percent range cannot support a claim, and the person reading it has no way to tell. The report now prints the median of three rounds and the interquartile spread of each. |
| M10 | Measuring the tree rebuild took four attempts, each wrong in a different way. | `undo` writes every path to disk, so it timed the file system. A fresh branch per sample grew the table being read. Editing one file on both sides made the land a conflict. Leaving `branch switch` inside the timer timed an operation that writes the whole tree. Each produced a plausible curve that described something other than the rebuild. What settled it was holding one variable fixed: at 500 files, `land` took 29, 20 and 30 ms with 5, 50 and 200 changesets of history, so the cost follows the files and not the history. |

| M11 | N5 sat in "not done" after it was finished. | A repository whose objects are all packed has no loose objects, and this list kept saying the bridge would fail on the first real one. Measured: a `git gc --aggressive --prune=now` repository with no loose object directories imports as 6 commits and 35 path changes, read through `src/store/packfile.rs`. A stale "not done" is worse than a missing line, because it is a claim about the present that was true in the past and nobody rechecks. |

## Not done, and why

| # | Not done | Reason |
|---|---|---|
| N1 | A workspace per agent by copying the tree. | The cost of a workspace is the whole tree. Sparse checkout, cheap branches and stash cover the need without a copy. |
| N2 | A local server and a SQL backend. | Both give up "one binary, one machine, no daemon". They are a separate design, not an increment. |
| N3 | A lock file for concurrent access. | It turns a working concurrent read into a failure, and a crashed process leaves it stuck with no honest way to prove it stale. WAL plus retries behaves better. |
| N4 | Guessing at another tool's behaviour to claim compatibility. | An unverified claim is worse than a missing feature. |

| N6 | Packing several small objects into one row. | It was built and measured, and it made the repository larger: the ratio at the time went from 6.6x git to 7.7x. A pointer into a segment costs more than the seven bytes it replaces, because it is a hash, two integers and a row header. The bodies did shrink, from 98,304 bytes to a 1,959 byte segment, but `object_packed` and its index spent 172,032 bytes finding them. Recorded here so the idea is not tried again without the number. The ratio on the current build is 14.9x; the packing result stands regardless of the base it was measured against. |
| N7 | Removing the per-path tables to close the storage gap. | The cost is spread over six tables that each hold a row per tracked path, and every one of them exists to make something faster: the maintained tree, the stat cache, the blame chain. Fewer rows is the fix, not smaller ones, and it costs a capability. Not done. |

## P1. A push must be inspectable before it happens

Pushing is when content leaves the machine, and a changeset carries an author string that is an address in practice. Until this existed, the only way to learn what a push disclosed was to push and look.

`remote inspect` reports the changesets, the object count, the payload size, and every author string, then separates the ones that name a person. `--check-identity` turns that into a refusal for a caller that wants a gate. A remote that cannot be asked what it already holds is reported as an estimate over the whole branch rather than guessed at, because a wrong number that looks precise is worse than an honest one.

## P2. Rewriting an author drops the signature, and says so

A signature covers the author field, because the author is part of what a reviewer is told the signer vouched for. Rewriting the author therefore invalidates it. Keeping a stale signature would turn a verified changeset into one that fails verification while still looking signed, which is worse than an unsigned changeset: the second is honest about what it proves.

## P3. A changeset id must not depend on its author

The id is derived once, when the changeset is created, and never recomputed. Everything from parent pointers to remote refs to the branch head is expressed in terms of those ids, so a rewrite that changed an id would have to rewrite the whole graph and every remote that ever received it. This is why `anonymise` can exist at all.

## P4. A replacement that is itself an identity is refused

Swapping one address for another is not anonymising. Accepting it would let somebody believe the payload is clean while it names a person exactly as before. The refusal costs nothing and prevents a false sense of safety.

## T1. A tag stores a changeset id, never the name it was given

`tag v2 main` used to store the string "main" as the changeset. The tag existed, appeared in the list, and resolved to nothing; the fault surfaced only when somebody read through it. Every revision name must be resolved before it is written, and a name that resolves to nothing must be refused rather than stored.

## T2. A tag may point at a branch, a changeset, or another tag

Following the chain at read time is what makes re-tagging honest. The walk is bounded, so a cycle written straight into the database is reported instead of hanging the process.

## T3. Blame reads its ignore list from the repository, not from local configuration

A tree-wide reformat or a symbol rename makes every line point at one changeset. True, and useless: the reader wants the change that last touched the line in substance. A list at the repository root means every clone inherits the same answer. A list that lives in local configuration gives two people two different histories of the same file, which is the one outcome a blame cannot afford.

## I1. "Nothing found" is not "nothing to find"

A review that reports no stale reference reads as a clean bill of health. That is a stronger claim than the search can support: a name built at run time or reached through an alias is invisible to a text search. Counting the places where that could happen, and saying so only when nothing was found, turns a silent gap into a stated one without hedging a definite finding.

The count comes from the same tree the search walked, so both answers describe one pass over one set of files. A count taken from a different set would answer a different question.

## G1. A check that did not run is not a check that passed

A gate reports on work nobody did when a skipped check counts as a pass. The failure is silent by construction: the run looks green, the sentence at the bottom says releasable, and the only thing wrong is that nothing was examined. Three outcomes must stay distinct, with different exit codes: passed, failed, and did not run.

## G2. A step name that matches nothing must refuse

`bench/gate.py <name>` runs one step. A mistyped name used to select nothing, print `0/0 gate steps pass`, and exit zero with the same sentence a full pass prints. Any selector must refuse a value it cannot honour, and should suggest the nearest name: a suggestion is the difference between an error somebody fixes and one they work around.

## O1. Output that was cut says where the rest is

A cap on a list leaves the reader knowing something exists and unable to see it. Every place that prints "and N more" names the command that lists all of them, and a cut line says how long it really was. The cost is a few characters; the alternative is a report nobody can act on.

## O2. Cutting a long line is opt-in, and the default is the whole line

A caller that gets a shortened line has no other place to fetch the original, so shortening by default removes information the caller cannot recover. `--max-line` exists for a caller that has decided a transcript is worth shrinking, and it states what it did.

## H1. Two layers, scored apart

A task can succeed while the tool behaved badly. Scoring only the deliverable reports that
combination as clean, and the harness benchmark literature puts the size of the gap at 31.1% of runs.
Every attempt is scored on whether the job got done and separately on five obligations about how.

A criterion must not accuse an innocent run. That is the failure that makes it useless rather than
strict: an instrument that cries wolf gets switched off. A command whose output was piped or
redirected away is not judged, and neither is a multi-line script, whose stdout belongs to no single
command inside it.

## H2. The bootstrap resamples tasks, never runs

Variance is a between-task term over the task count plus a within-task term over tasks times runs.
Adding runs shrinks only the second, and on agent work the first is usually larger. Resampling runs
would treat repeats of one easy task as independent evidence and report an interval too narrow to be
useful.

One task reports [0, 100]. A zero-width interval from a single observation is certainty nobody
earned.

## H3. A passing score needs a mutation test to mean anything

A deterministic reference answer passes every time, so the interval is zero by construction: that is
a property of the instrument, not a fact about the tool. Planting a known defect and requiring that
something catches it is what turns a score of zero defects into evidence.

Mutation found four faults in this harness that a passing run could not: a criterion reading a
truncated tail it could never parse, a criterion judging a script's concatenated output as if it
belonged to one command, and two mutants whose planted defect never reached the path they claimed.

## M1. A tool catalog is paid for on every request

Tool definitions travel with every model call, so an agent pays for the tools it never invokes. The gesta catalog is 4,426 bytes, about 1,106 estimated tokens, and it was paid again on every call because `tools/list` carried no cache hint. It now carries `ttlMs` and `cacheScope`, which the current spec requires for a client to cache at all.

The lesson is not "fewer tools". A smaller catalog that takes more steps costs more than a larger one that answers in one, and the published rebuild that cut 15 tools to 4 moved the context meter only from 1.1% to 0.8% while halving the number of calls. What matters is the cost per completed task, not the size of the list.

## M2. An argument error is not a server fault

Every tool failure used to return -32603, which tells a client the server broke. A missing `path` is the caller's mistake and JSON-RPC has -32602 for it. A client that cannot tell the two apart either retries a request that will never succeed or reports a fault that does not exist.

## M3. Tool selection is a separate thing to test

Calling a tool directly tests whether it works. It says nothing about whether anything reading twelve descriptions can tell them apart. `gesta_status` and `gesta_brief` both answer "what is going on", and a wrong choice returns a plausible answer, so the mistake never surfaces as an error.

The eval scores selection, arguments and restraint separately. Restraint matters most: a request no tool answers must be declined, because a forced fit turns "I cannot" into an action.

## S1. Blame is stored as ranges, and the author is not stored with it

A row per line repeats the changeset, the author and the timestamp for every line of every file. This project had 62,824 such rows carrying one distinct changeset, and 90% of the database was that table and its indexes. A range says the same thing once: these lines, from this changeset.

The author and the timestamp are not columns here. They have one home on `changesets`, and a reader joins for them. Duplicating a value that has one home is how a database ends up mostly repetition, and making the duplicate smaller does not compete with not writing it.

Measured: 9,236,480 bytes to 901,120 on this project, and 550,338,560 to 73,469,952 on a 10,669-file vault. Against git, 10.16x became 1.36x.

## macOS is built, not tested, and a manual dispatch says why

`macos.yml` has never run a step. It exists, it is correct on paper, and every attempt to give it a
machine has ended the same way. The last attempt was a manual `workflow_dispatch` on 02/12, which rules
out the queuing behaviour of pull-request runs:

```
created    2026-12-02T12:06:05Z
job        test (macos), runs-on macos-latest
started    2026-12-02T12:06:07Z
ended      2026-12-02T12:21:09Z   cancelled
runner     ''        steps executed  0
```

Fifteen minutes in the queue, no runner assigned, cancelled by GitHub. So the platform is:

- **built**: `release.yml` cross-checks the two darwin targets on a tag, and that build is green;
- **untested**: no job of this workflow has ever executed a step, so nothing on macOS has ever been
  asserted.

The decision this leaves open is not technical. A macOS runner costs money on a private repository, and
the alternative is to keep the workflow as a correct file that never runs, which is what it has been for
months. Writing "supported on macOS" next to "built, never executed" is the kind of claim this project
does not want, so the status is stated plainly instead: a darwin binary is produced and nobody has run
it.
## Correction: macOS has a runner, and the job now says so

The earlier entry in this file said no macOS runner was available: a manual `workflow_dispatch` on
02/12 sat queued for fifteen minutes with an empty `runner_name` and was cancelled. That reading was
wrong. The repository is public, so macOS runners are free and available; the job was waiting in a
queue, not missing a label.

A later dispatch on the same day got one:

```
job      test (macos)   runner: GitHub Actions 1000002317   labels ['macos-latest']
result   failure at step 'Lint'
```

And the failure was a real platform bug, which is the point of testing the third platform:

```
error: constant `MAX_NAME` is never used            src/store/treeindex.rs:18
error: struct `Entry` is never constructed          src/store/treeindex.rs:25
error: enum `Node` is never used                    src/store/treeindex.rs:32
```

`treeindex` is the lookup structure shared by the two mount drivers, one Windows and one Linux. On
macOS neither driver compiles, every item in it is dead, and `clippy -D warnings` refuses the build.
Linux and Windows both consume it, so neither leg could see this.

The module stays compiled on every platform because its tests are meant to run everywhere; it now
carries `#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]`, which says exactly
that: the code is not dead, this platform has no driver for it.

## macOS mounts through NFS, because a runner has no keyboard

macFUSE is a kernel extension. Installing it needs a human to approve it in System Settings, and a CI
runner has no screen, so the FUSE driver cannot be exercised on the only macOS machine this project
has. FUSE-T avoids the kext by serving NFSv4 in userspace, but `fuser` cannot mount it (the INIT reply
size and the stream socket differ), which would mean a second driver written against its private ABI.

What a runner does have is an NFS client in the kernel and root. So `gesta mount` on macOS serves the
branch as an NFSv3 server on `127.0.0.1` and asks the kernel to mount that. The lookups are the same
`store::treeindex` the Linux driver uses; only the wire changes.

Measured on `ubuntu-latest` with the Linux kernel as the client, which speaks the same protocol:

```
127.0.0.1:/main on /tmp/tmp.a1LgZ8U4ha/mnt type nfs
  (rw,vers=3,rsize=65536,wsize=65536,soft,nolock,proto=tcp,port=45777,mountport=45777,mountproto=tcp)
mounted branch main at /tmp/tmp.a1LgZ8U4ha/mnt through NFS on port 45777 (read-only)
-r--r--r-- 1 root root 20 Jan  1  1970 hello.txt
echo nope > hello.txt   ->  Permission denied
```

The `rw` in that line is the client's idea of the mount; every mutating procedure answers
`NFS3ERR_ROFS`, and the write above is refused by the permission bits as well, which is the second
lock rather than the only one.

Three things this settles and one it does not:

- the protocol is right: a real kernel client mounted it, read two files, and could not write;
- the server needs no kext and no privileged port: NFS and mountd share one listener, named with `-p`
  and `mountport=`, so no portmapper runs;
- `--via nfs` makes the same path testable on a free runner, which is why `nfs.yml` runs on every push
  that touches the server;
- it does not prove `mount_nfs` itself, which is macOS-only. `macos.yml` runs the same commands with
  `sudo`, and the job queues for a machine like every other macOS job here.

### The line that made it mount: UDP

The mount failed with `Connection refused` and then, once a portmapper existed, hung with no reply at
all. Both symptoms had one cause: **the portmapper and the mount protocol are UDP services.** macOS
asks port 111 over UDP; a TCP-only listener answers nothing, and `mount_nfs` reports that as a refused
connection rather than as a protocol it could not reach. With `mountport=` alone it waits for a reply
that never comes.

Measured on `macos-15-intel`, the label that answers while the arm64 pool keeps cancelling:

```
mounted branch main at /var/folders/.../mnt through NFS on port 49179 (read-only)
-r--r--r--  1 root wheel  20 Jan  1  1970 hello.txt
grep 'hello from a branch'  -> matched
grep 'fn main'              -> matched
echo nope > hello.txt       -> Permission denied
```

So macOS is no longer "built, not tested": a real Mac mounts a branch, reads two files, and cannot
write to either. Five things had to be true first, and four of them were only visible on a Mac:

1. `Cmd::Mount` in the dispatch match on macOS (a `cfg` that excluded it failed the build with E0004);
2. the mount protocol answered for versions 1, 2 and 3, with a 32-byte handle for version 1;
3. `sec=sys` in the option list, or `mount_nfs` assumes kerberos;
4. a portmapper on 111, because `mount_nfs` asks it before anything else;
5. and both the portmapper and the mount protocol answered over **UDP**, which is what this entry
   exists to record.

## Scion: what this repository takes from it, and what it declines

Anthropic published "Redesigning source control at Anthropic" on 13/10/2026. It describes Scion, the
in-house system the company built to replace git for its monorepo, and Antique, the review surface on
top of it. Scion is internal, is not released, and its author says it is not a general git
replacement. The figures below are the author's own and are not independently benchmarked; they are
here for the shape of the problem, not their size.

- merged changes per day: about 2,500 in May 2026, over 30,000 by September
- main-branch history: almost 100 GB; a compressed working copy: over 25 GB
- CI checkouts: about 25 million per day, over 600 PB per day at naive fetch sizes
- at peak, several hundred internal git mirrors, which no longer scaled
- after migration: 200x smaller infrastructure footprint, checkouts in seconds not minutes

The pressure is what matters: once nearly every client is an agent or a CI job, git pays for an
offline-first design almost nobody uses, and the price of that unused property grows with the
repository. The six principles are compared below with what this repository does today, the gap named
where one exists rather than rounded off.

**Clients are always online.** Scion fetches on demand and assumes a reachable server. gesta is
local-first: the store is one SQLite file beside the checkout and every command works with no network.
`gesta serve` exposes the same store over HTTP, and push/pull move changesets between stores with a
pin that notices a changed peer. Local-first stays, because the offline case here is an agent in a box
with no route out, and that agent still commits.

**Client-server asymmetry.** Scion's server answers history and blame questions, creates commits and
performs merges; the client keeps a bounded cache and lays out files. gesta's CLI opens the database
itself by default, so on one machine the client is the server. The read path over `serve` landed in
0.19.0: `GET /v1/log`, `/v1/history`, `/v1/blame`, `/v1/diff`, `/v1/grep` and `/v1/merge-base`
answer with the same JSON as the local commands, `gesta --remote <name|url> <read command> --json`
asks a remote without cloning, and `/v1/tree` plus `gesta fetch-tree` lays out a subtree through
the object cache. A client without a local working copy can also write through `POST /v1/changeset`;
it can publish in the same request with `commit: true` and supply `Expect-Head` to reject stale writes.
The CLI still writes locally by default.

**Every query is also an API.** Scion's automated bisect and revert pipelines need it. gesta has 25
MCP tools and the `/v1` HTTP routes, and the docs gate asserts that every surface the docs name still
answers (95 of 95 on 13/12/2026). The parity is checked, not claimed. The answer shapes are the weaker
part: MCP answers an object with a `schema` field since 0.14.1, while the CLI prints bare arrays on
purpose, for `jq '.[0]'`.

**Horizontally scalable, no packfiles.** gesta's native store has no packfile concept: content
addressed blobs, tree rows and changeset rows live in SQLite, and a stored file never changes, which
is what makes caching safe. Packfiles exist only at the git bridge, where the format demands them. One
SQLite file means one writer and one disk, so the honest statement is that gesta scales to a
repository, not to a fleet of servers.

**Cheap, incremental, lock-free commits, with a ref move as a compare-and-swap.** A commit here
appends rows and updates one branch row inside a transaction, the same separation Scion makes, and the
worktree cache turns an unchanged file into a stat rather than a read. The second half was the gap
when this was written: the push path read the remote head, then checked fast-forward on arrival, so
between those two moments another writer could land and the refusal arrived after the whole body had
been decoded. Closed in 0.16.0 by an `Expect-Head` header that every push now sends, and closed
properly in 0.16.1: the header check answers before the body is read, but the decision that moves the
branch - the expected head and the fast-forward rule - now runs inside the transaction that writes, so
there is no longer a moment between deciding and acting for another push to land; see "A push says
which head it was prepared against" at the end of this file. The remaining commit cost is the stat
per tracked file when no watcher is running: a running `gesta watch` feeds a dirty journal so
`changeset create` rehashes only changed paths, and otherwise - watcher absent, journal overflow,
or a missing cache entry - the full scan runs. A directory event rescans that directory subtree
against the stat cache instead of scanning the whole worktree, so a directory created or renamed
in one burst no longer costs a full walk.

**The working copy is optional and sparse by design.** `--sparse` limits both the snapshot and the
checkout, `gesta mount --via fuse` materialises files on demand, `attach` keeps a git checkout in
step, and `archive` writes a whole repository to one file. The read protocol landed in the unreleased
work after 0.19.0: `GET /v1/tree?rev=&path=` returns the paths and hashes under one prefix, and
`gesta fetch-tree <rev> --path <prefix> --dest <dir> --remote <url>` fetches only the missing blobs
through `/v1/object` into `.gesta/cache/objects`, refusing path and metadata escapes before writing.

**Derived data.** This is the idea worth copying literally. Scion defines blame, path history,
commit-graph skip lists and copy detection each as a recursion over a changeset's parents, computed
eagerly or deferred per type, through one generic mechanism. gesta has the same shape at a smaller
scale: `src/repo/blame.rs` rebuilds a blame chain per path, `mark_blame_pending` defers the work and
`ensure_blame` fills it on demand; tree ids exist so a read does not walk history; `worktree_cache`
holds one row per path with its stat and hash. The generic mechanism exists since 0.19.0
(`src/repo/derived.rs`, `derived_data` table): each kind declares its parent need, state and version,
and one `derive` function resolves missing ancestors. Blame is registered eager; `renames` is the
first lazy shipped kind, needing no parents and caching the default 0.5 similarity threshold when
first asked (`gesta derived renames <changeset>` reads it). Copy detection (`copies`) is a lazy kind
for exact-content copies from the first parent, and commit-graph skip lists (`skip_list`) are a lazy
kind recording first-parent ancestors at distances 1, 2, 4, ...; all are readable through
`gesta derived <kind> <changeset>`. Path history is already materialised in `file_versions`. The community
also noted that this recursion closely resembles Meta's Mononoke (2017, open source); that is a reason
to read Mononoke as well, not a reason to discount the post.

Adopted in order, each a change this repository owes:

1. Refuse a stale commit. Done in 0.15.0: a changeset whose file moved on is refused rather than
   recorded, with the paths named.
2. A compare-and-swap on push. Done in 0.16.0: every push sends `Expect-Head`, the head its bundle was
   built from, and the server refuses with 409 when the branch has moved. Scion's "CAS on one row",
   expressed in the protocol gesta already speaks, and no flag: a push has no use for a lease that
   differs from its own base.
3. Read queries over `serve`, so a job without a store can ask for a diff, a file, or a merge base.
   Done in 0.19.0: the `/v1` read routes and `gesta --remote <name|url> <read command> --json` use
   the same JSON builders as the local commands; `/v1/tree` and `gesta fetch-tree` add subtree
   checkout over the object cache.
4. Commit cost proportional to the change. The cache already avoids rehashing; the remaining cost is a
   stat per tracked file, and `gesta watch` proves the dirty set can be tracked. Done in the unreleased
   work after 0.19.0 when a watcher is running: `changeset create` rehashes only journal-dirty paths.
   Without a watcher or after a journal overflow the full scan remains; directory events already
   rescan just their subtree.

Declined, with the reason:

- online-only: an agent in a box with no route out still commits here;
- few refs: branches are cheap rows and the model depends on them;
- server-side commit as the only path: `serve` accepts a write, the CLI keeps its own;
- dropping the merge queue: `docs/queue.md` has one, with a compare-and-swap of its own, and at this
  scale it still pays for itself.

## A push says which head it was prepared against

A push used to be a claim about the future of a branch. The client read the remote head, built a
bundle from it, and posted the bundle without saying which head it had read; the server applied the
bundle and only then asked whether the branch had moved. Two writers who read the same head could both
reach the server, and the loser's answer was a fast-forward refusal produced after the whole body had
been decoded and every object in it stored, phrased in terms of ancestry rather than the two heads. The
window is small and the outcome was correct, which is why it stayed: nothing was lost, but the sentence
was about the wrong thing and the cost was paid by the caller who had already lost.

`Expect-Head` closes it. The client sends the head it built the bundle from on the same request, as a
header beside the body, and `POST /v1/bundle` and `POST /v1/bundle/stream` compare it against the
branch before they touch the body: one row read, no writes, and a 409 that names both heads. The header
is not a flag. git has `--force-with-lease` because a push there can state a lease separately from the
objects it sends; here the two cannot usefully differ, so the honest design is that every push is a
compare-and-swap and the user has nothing to remember. `-` means a branch with no head yet, the same
spelling `/v1/branches` uses, so creating a branch is a compare-and-swap too.

The refusal is its own exit code, 6, and its own error code, `Conflict`. It was exit 2, which means
"your command is wrong": a script that retried on 2 would fix nothing, and one that followed the advice
for `Remote` would check a URL that had answered correctly. Nothing is wrong with the request, the
token or the network; the same command succeeds after a pull, which is what the message says.

Evidence, 13/12/2026. A unit test posts a body that is not a bundle at all and asserts the refusal
names both heads, which only passes if the check ran before the decoder; with the head the store
actually holds, the same body dies in the decoder, so the assertion means something. End to end, two
clones read head `csb6db2f8f641a`; the first push landed as `csc95109f0eb6e`, and the second, held at a
proxy so the order was deterministic rather than hoped for, was refused with `remote branch main is at
csc95109f0eb6e but this push was prepared against csb6db2f8f641a` and exit 6. The remote store then held
`csc95109f0eb6e` over `csb6db2f8f641a` and no third changeset. A tee proxy beside the same server
recorded `Expect-Head: cs44fdbbdc33dd` on the `POST /v1/bundle` of an ordinary push, which is the header
being sent by the client and not only accepted by a test.

The ancestry check stays, and it moved. A client from before this header sends nothing, and it must
still be refused: later, vaguer, and correct. Removing it would trade one silent rejection for a
compile-time assumption about every client in the world.

What 0.16.0 shipped was a check, not a compare-and-swap. The header was compared in the handler, before
the body; the bundle was then applied by a separate call that read the branch, wrote the objects and
moved the ref. Between those two moments a second push could land, and the first push was accepted
against a head that no longer existed: measured 13/12/2026 with two pushes prepared against the same
head and one held behind a proxy, both answered 0 and the branch ended on the second push's head with
the first push's changeset unreachable. The same shape explained the 409 that lost: the refusal was
produced by rolling the ref back outside the transaction that had moved it.

0.16.1 puts the decision where the write is. `apply_bundle_checked` opens an immediate transaction,
compares the branch head against the expectation, and walks `ancestors` of the new head to require the
old one, all before the commit; a refusal ends the transaction and leaves nothing behind. The same call
serves both receive routes, because the streaming route had a copy of the logic that checked the header
and nothing else - a chunked push, which is what a push over a megabyte becomes, could take a branch
back to a head that did not contain it. Its test fails on the previous code and passes on this one.
With one push held three seconds and a second push landing first, the loser now answers exit 6 with
`remote branch main is at ... which this push does not contain; pull first` and the winner's changeset
stays reachable.

The DEFERRED transaction was the other half. Under WAL a deferred transaction reads, then upgrades to a
writer, and if another writer committed in between the upgrade returns `SQLITE_BUSY` at once -
`busy_timeout` does not cover that case - so the push that lost the race could answer 400 "database is
locked" without ever reaching the comparison. An immediate transaction takes the write lock at the
start, which turns the race into a wait and then into an ordinary head mismatch with a sentence to
read.

## A busy store answers 503, not 500

A push that arrived while another writer held the store's write lock for longer than `busy_timeout`
came back as `500: database is locked`, and a push through the bundle route came back as
`400 Bad Request`. Both statuses say something false. 500 tells the client the server has a defect,
and its own retry logic, if any, is written for 5xx-that-means-transient, which this is; 400 tells it
the bundle is malformed, which sends it looking at bytes that are fine. The truth is the third thing:
the request was correct, the store was occupied, and the same request succeeds later.

The classification lives at the HTTP edge because that is the last place that knows what the request
was. The store returns `Box<dyn Error>`, so a busy failure reaches a handler as a bare
`rusqlite::Error`; `crate::store::is_busy` already asked the driver which codes mean "someone else is
writing", and the handlers downcast to reuse that answer rather than matching on the message text,
which SQLite owns and may reword. Three kinds of route needed the same treatment: the changeset route
(`ChangeErr`), the two bundle routes (`ApplyError`), and every route that turns a handler error into a
status through `status_of`. Fixing only the first left the push path answering 500, which the first
end-to-end run showed.

503 says the store is busy. `Retry-After: 1` says when to come back, and it is produced in `to_bytes`
for every 503 this server emits, so the readiness probe answers with it too. The body keeps SQLite's
own sentence, because an operator reading a log wants to know which lock it was; a client reads the
status and the header and never parses the text.

`busy_timeout` became a setting (`GESTA_BUSY_TIMEOUT_MS`, default 30000, raised to 100 when lower) for
two reasons: an operator on slow storage can wait longer without a rebuild, and the test can hold a
lock past the timeout without sleeping thirty seconds. Reading the variable at every connection open
is deliberate; a server restarted with a new value gets it, and nothing has to be threaded through.

`bench/lock_wait.py` had one side of this and now has both. Its first phase holds the lock for three
seconds under the default timeout and checks the push waits and lands, which it did before and still
does (2.7 s). Its second phase starts the server with an 800 ms timeout, holds the lock for three
seconds, and checks the push answers 503 in 0.8 s, that the text does not contain 500, that the body
still names the lock, and that the same push lands once the lock is released. The unit tests cover the
same classification at the response layer for both 503 and the unchanged 500 on a genuinely broken
store.

## A store that outgrew small pages is rewritten at 4096

The database opens with 512-byte pages because an empty store is thirty tables of nothing, and at
4096 it costs 120 KB where at 512 it costs 15 KB. That trade is right while a repository is young and
wrong once it holds a tree: the 100,000-file fixture is 55 MiB at 512 and 44 MiB at 4096, and one scan
reads 12 ms less on the smaller file because eight times fewer pages are fetched for the same rows.
Both effects point the same way, which is the tell that the page size, not the data, was the cost.

Nothing new is asked of the user: the change rides on the `VACUUM` that `gc` already performs, and
`PAGE_SIZE_GROWN` with `GROWN_ABOVE_BYTES` decide it in `store::vacuum`. The threshold is 8 MiB,
well past where 120 KB of page rounding matters and well before the difference is measurable.

The one non-obvious step is WAL. SQLite reads a page-size pragma in WAL mode and then keeps the old
size for the vacuum, so the first version of this test failed with the store still at 512. Leaving WAL
for the length of the rewrite is what makes the setting take; the connection returns to WAL before the
truncate checkpoint, so the file on disk ends in the log mode every later open expects. Both halves are
held by tests: a filled store ends at 4096 with every row kept, and a small one stays at 512.

Measured 13/12/2026 on the 100,000-file fixture at `/tmp/gesta_scale/g100000`: before `gc`, 512 pages,
55 MiB, `gesta status` median 147.9 ms over 21 runs; after, 4096 pages, 44 MiB, median 134.2 ms.

## A scan answers from one packed blob instead of 100,000 rows

Schema 13 adds `cache_pack`, a table with one row, holding two BLOBs: the worktree cache and the
committed tree, each encoded in path order. The rows stay and remain the authority. A blob is an answer
to a question already asked, so any store that cannot read it reads the rows instead and comes to the
same result.

The cost it removes is not the query. `load_cache` was 84 to 89 ms of a 126 ms scan over 100,000 files,
and almost all of it was column conversion: a `String` per path, a hex `String` per hash, and 100,000
insertions into a hash map that the scan then reads once per file, in path order. The map is the wrong
shape for a walk that is already sorted. One buffer plus one forward cursor answers the same question
with a comparison per line and allocates nothing until a hit is used.

The non-obvious part is the cursor. It only moves forward, which is what makes the read one pass, and
which also means a blob whose entries are out of order would stop matching half the tree and report
those files unchanged without comparing them. So the reader checks strictly increasing paths, exact
count, a length that lands on the last entry, and header magic with a format digit, and rejects the
whole blob as a unit when any of it is off. `MIN_ROWS` is 512: below that the row read is cheap and a
second copy costs more explanation than it saves.

The same shape answers the committed tree, where the saving is smaller because the row read there was
already a single query, and both are held by a test that builds a blob-backed store, edits one file, adds
one and removes one, and checks the packed answer matches the row answer path for path.

Measured 14/12/2026 on box hermes-work, 4 vCPU, 100,000 files in 500 directories, 21 interleaved rounds
on one tree copied twice: base 0.16.2 at 302.4 ms (p10 229.0, p90 317.4) against this branch at 201.8 ms
(p10 174.0, p90 230.6), 1.50x. `GESTA_PROFILE=1` names the path it took: `cache pack: packed=true
store=0 ms, sort walk 12 ms`, `tree pack 19 ms, 100000 rows, packed=true`, `hash_file calls 0`. The load
line times the whole load phase, walk included, and read 91 ms here against 114 ms on the base binary on
the same tree, where that phase builds a map of 100,000 rows. What is left is the walk, 44 ms, and the
stat, 34 ms, of a 110 ms scan.

## A scan stats files through the directory handle it is already holding

The walk used to read every directory into a list of paths, drop the directory handles, and stat
the paths in four threads. That made the stat phase parallel, but each of 100,000 stats re-walked the
absolute path through the kernel and the walk carried an allocated `PathBuf` beside every relative
path. `DirEntry::metadata` already calls `fstatat` on the readdir directory descriptor, so taking the
metadata while the entry is in hand removes both the path allocation and the repeated component
lookup, and lets each directory be read and stats together on the same worker.

On 16/12/2026 on the 100,000-file fixture in `/tmp/gesta_scale/g100000`, `GESTA_PROFILE=1` moved
walk+stat from 76 ms to 55 ms and the full `bench/status_vs_git.py --rounds 21` pair from 1.51x git
to 78.1 ms against git 79.1 ms, 0.99x. `gesta status` is now level with git on this fixture, not
faster: the remaining 55 ms is the 100,000-entry live-tree walk and stat, while the cache_pack and
tree_pack reads finish underneath it. The same measurement on a VACUUMed 4096-page copy read 73.0 ms
against the 0.21.0 binary at 104.5 ms, 0.70x.

## A blob leaves with the rows it counted

The blob is only trustworthy while the table it summarises is the table it was built from, and two
paths broke that without anyone noticing.

`prune_cache` deletes rows whose paths are gone. It did not touch `cache_pack`, so after one deleted
file the blob still said 600 while the table held 595. Every later scan then compared `cached` against
a count that named a tree no longer on disk, called the cache stale, and the blob was never written
again: the packed path switched itself off for the life of the repository, silently, from the first
deletion onward. The blob and the rows now leave in one transaction, because the blob is one block and
half a block cannot be patched; the next scan rebuilds it from a table it just proved equal to the tree.

`gc` swept unreachable objects and left two kinds of dead weight behind. `tree_pack` is keyed by the
tree a branch names, and a branch reads only its own head, so every commit added a row no read could
ever reach, one per commit, forever. `cache_pack` was kept when its count no longer matched
`worktree_cache`, which is the same lie in the other direction. Both are dropped now, and neither
counts toward the object total `gc` reports: they are caches, not content, and the functions that
return that number are asserted on object counts.

Measured on a real store, 600 files, one commit, five files deleted: before the fix `cache_pack`
stayed at `(600, 54614)` against 595 rows; after it, `(None)` with the rows, then `(595, 54159)` on the
scan that found the table whole. Two commits left `tree_pack` at 2 rows; `gc` leaves 1. The pruning
test also never ran: its rows carried no `cache_version`, `load_cache` filters on that column, so it
passed by pruning nothing. It now inserts the current version and asserts the two rows reach the scan,
because a test that can go quiet is worse than no test.

## Derived data goes through one registry

Every derived value - blame today, path history and copy detection later - is a function of a
changeset and the values of the parents it asks for. The registry makes that shape explicit: a kind
declares its parent need (first parent or all), whether it is eager or lazy, and a version, and one
table stores `(kind, version, changeset, value, state)`. Blame was the first migrated kind and now
writes its value while the projection recomputes, so the value is eager and cacheable by changeset.

The alternative is a table and a writer per kind. That is how `blame_ranges`, tree ids and the
worktree cache grew, and it means the next derived value needs a migration and another update path
at every commit site. The registry costs one extra lookup per commit and rewrites nothing already
stored: bumping a kind's version computes a new key without touching changesets, and a lazy kind
walks only to the nearest cached parent. Blame stays indexed in `blame_ranges`; readers do not pay
for the registry. What would reopen this: a kind whose value cannot be encoded as one string, or a
read path that needs the derived row inline without a join.

## A push that drops history is refused, not only compared

The receive-pack protocol has no force bit. git decides on the client whether a non-fast-forward
update may be sent, and the server sees only the `old` value the client claims and the `new` head it
asks for. Both push paths compared `old` with the head they held and then moved the branch. Matching
`old` says the client read the current head; it does not say the new head contains it. So
`git push --force` moved a branch to an older commit and the server answered `ok`.

Both paths now ask `store::is_ancestor(old, new)` before moving a branch, refuse a rewind with
`ng <ref> this push is not a fast-forward; the branch would lose history` and record it with
`audit::local::push_refused`. A branch with no head has nothing to lose, so creating one is
unaffected. The empty-pack path is covered by the unit test
`a_push_that_rewinds_a_branch_is_refused_and_audited`; the packed path by the `git-push` gate step,
where a real `git push --force` after `git reset --hard HEAD~1` is refused and `main` keeps its
content. The unit test fails when the check is removed, which is what makes it evidence.
