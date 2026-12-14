//! The changeset commands.

use super::*;

/// Create a changeset, recording which session produced it and why.
///
/// When an agent writes most of the code, the reason behind a change is part of the
/// change. A message says what happened; the session and intent keep it attached to the
/// conversation that produced it, so a reviewer can ask why instead of guessing from the
/// shape of the diff.
///
/// A snapshot covers the whole tree unless `paths` names some, which is what lets two writers share
/// one checkout without recording each other's files.
pub fn cmd_changeset_create_paths(
    message: &str,
    author: &str,
    session: Option<&str>,
    intent: Option<&str>,
    paths: &[String],
    hunks: &[String],
    commit: bool,
) -> ZResult<String> {
    let (root, conn) = open_repo()?;
    let branch = current_branch(&conn)?;

    // Before the snapshot, not after: a hook that refuses a tree has to refuse it while refusing costs
    // nothing. This is also the only point where a hook can see what is about to be recorded rather
    // than what already was.
    repo::hooks::run(&root, "pre-changeset", &["changeset", &branch])?;

    let snapshot = store::with_retry(|| {
        repo::create_changeset_scoped(&conn, &root, message, author, paths, hunks)
    })?;
    let outcome = match &snapshot {
        Some(cs) => SnapshotOutcome::Created(cs.id.clone()),
        None => SnapshotOutcome::Nothing(skipped_directories(&conn, &root, &branch)),
    };
    create_outcome(&branch, outcome)?;

    let Some(cs) = snapshot else {
        // `create_outcome` returned the error for this case, so reaching here is impossible today.
        // Kept as a plain return rather than `unreachable!` so a future change to `create_outcome`
        // degrades into "no output" instead of a panic in the middle of a repository operation.
        //
        // The empty string is the honest answer for "no changeset exists": a caller that asked for
        // `--commit` must not commit something it was not given, and an empty id fails that lookup
        // rather than committing whatever happens to be pending.
        return Ok(String::new());
    };
    // Recorded after the row exists, because the id comes from the snapshot.
    if session.is_some() || intent.is_some() {
        conn.execute(
            "UPDATE changesets SET session = ?1, intent = ?2 WHERE id = ?3",
            rusqlite::params![session, intent, cs.id],
        )?;
    }
    println!(
        "created changeset {} ({} file(s), branch {})",
        cs.id,
        cs.files.len(),
        branch
    );
    for (rel, old, _) in &cs.files {
        println!(
            "  {} {}",
            if old.is_none() { "A" } else { "M" },
            crate::support::quote::path(rel)
        );
    }
    for rel in &cs.deleted {
        println!("  D {}", crate::support::quote::path(rel));
    }
    // "next:" is an instruction, and an instruction that is wrong is worse than none: with
    // `--commit` there is no next step, and printing one sends the reader to run a command that
    // refuses because the changeset is already committed.
    if !commit {
        println!("\nnext: gesta changeset commit {}", cs.id);
    }
    Ok(cs.id.clone())
}

/// What a snapshot request produced, and how the command reports it.
///
/// Split from the command so a test can drive the decision against a real repository: the command
/// opens the repository from the working directory, which a test process cannot change safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SnapshotOutcome {
    Created(String),
    /// Nothing to snapshot, and the directories the walk refused to read.
    ///
    /// The list is why this is not a unit variant. A file written into `node_modules/`, `target/` or
    /// another convention directory is not on the path the snapshot walks, so `create` answers
    /// "nothing to snapshot" for a tree the user just edited - true, and useless: the reason is that
    /// a directory was skipped, not that the files match. Measured on a fresh repository holding only
    /// `node_modules/pkg/index.js`: `changeset create` exited 1 and `status` said
    /// `working tree clean (0 files tracked)`, with the skip mentioned only in a trailing note.
    Nothing(Vec<String>),
}

/// The status a snapshot outcome reports, and the one line that changed for #338.
///
/// `Nothing` used to print a note and return `Ok(())`. A caller running twenty parallel `create` +
/// `commit-all` pairs got exit 0 from all forty commands while only two of twenty changesets existed,
/// because another writer had already committed the files a `create` was about to snapshot. The note
/// went to stdout and the status said success, so the only way to notice was to count `log`
/// afterwards. `Nothing` keeps its message and gains exit 1.
pub(crate) fn create_outcome(branch: &str, outcome: SnapshotOutcome) -> ZResult<()> {
    match outcome {
        SnapshotOutcome::Created(_) => Ok(()),
        SnapshotOutcome::Nothing(skipped) => {
            // A skip is named first when there is one, because it is the answer that tells the caller
            // what to do next. "Nothing to snapshot" beside a tree the user just wrote into reads as
            // a bug in that command; "a directory was not read" reads as what happened, and names the
            // flag that records a path from it anyway.
            let message = if skipped.is_empty() {
                format!("nothing to snapshot: working tree matches branch {branch}")
            } else {
                let names = skipped.join(", ");
                format!(
                    "nothing to snapshot: working tree matches branch {branch}, and {names} \
                     {} not read because convention directories are skipped. If the change is \
                     inside one, name it: `gesta changeset create <message> --path <that/path>`",
                    if skipped.len() == 1 { "was" } else { "were" }
                )
            };
            Err(Box::new(crate::error::Error::new(
                crate::error::Code::Other,
                message,
            )))
        }
    }
}

/// The convention directories the walk refused to read, for the message a failed `create` prints.
///
/// Called only on the `Nothing` path, so a successful snapshot pays nothing for it. A failure here is
/// not worth failing the command over twice: the message that matters is "nothing to snapshot", and
/// this list only says which reason to name beside it.
fn skipped_directories(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    branch: &str,
) -> Vec<String> {
    match crate::repo::diff_worktree(conn, root, branch) {
        Ok(d) => d.skipped_dirs,
        Err(_) => Vec::new(),
    }
}

/// The changeset a commit names, or the only pending one when the caller named none.
///
/// A session usually has exactly one pending changeset, and requiring its id there costs a round
/// trip whose whole content is a value the program already knows. With several pending, the id
/// stays required: picking one silently would commit work the caller did not name.
fn resolve_commit_id(conn: &rusqlite::Connection, id: Option<&str>) -> ZResult<String> {
    if let Some(id) = id {
        return Ok(id.to_string());
    }
    let pending: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM changesets WHERE status = 'pending' ORDER BY created_at, rowid",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    match pending.len() {
        0 => Err(bad(
            "no pending changeset to commit: make one with `gesta changeset create`".to_string(),
        )),
        1 => Ok(pending[0].clone()),
        n => Err(bad(format!(
            "{} pending changesets, so the id is required: {}",
            n,
            pending.join(", ")
        ))),
    }
}

/// Commit one changeset through everything a commit has to pass.
///
/// There were five paths that commit a changeset and four of them called `commit_one` directly, so
/// the secret scanner, both hooks, the undo record and the audit line existed only on the text form.
/// The scanner is a security gate, and the form agents use was the one without it - a credential in a
/// file could be committed through `--json`, `apply`, `commit-all` or `brief --fix` and nothing
/// printed or logged a word. `changeset.rs:99` was the reference path, so the five steps are lifted
/// here and every caller goes through this function; adding a sixth caller cannot skip them by
/// forgetting.
///
/// Returns the number of files the commit moved, which is 0 when the changeset was already
/// committed. The two hooks still run in that case, because they are the caller's answer to "a commit
/// is about to happen", and only the commit itself is idempotent.
pub(crate) fn commit_checked(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    id: &str,
) -> ZResult<usize> {
    // A changeset is a snapshot of the moment it was made. Committing one whose file has moved on
    // records the bytes from that moment, and neither the store nor the history says the file
    // disagreed: measured on 0.14.1, `create`, edit, `commit` answered exit 0 and `show HEAD:a.txt`
    // returned the old line. `status` warned about exactly this and the commit ignored the warning,
    // so the warning was decoration. Refusing is the only answer that keeps the history honest;
    // nothing is written, and the changeset stays pending.
    let stale = crate::cli::cmd_repo::changeset_out_of_date(conn, root, id)?;
    if !stale.is_empty() {
        let mut msg = format!(
            "changeset {} no longer matches the working tree: {}\n\
             the snapshot holds the bytes from the moment it was made, so committing it now would \
             record what {} used to say",
            id,
            stale.iter().take(5).cloned().collect::<Vec<_>>().join(", "),
            if stale.len() == 1 {
                "that file"
            } else {
                "those files"
            }
        );
        if stale.len() > 5 {
            msg.push_str(&format!("\n  ... and {} more", stale.len() - 5));
        }
        msg.push_str(
            "\nsnapshot the tree as it is now: `gesta changeset create \"<message>\"`\n\
             to record the old bytes on purpose, put them back on disk first",
        );
        // Not a usage error: the command was typed correctly and the snapshot is intact. The same
        // code `land` uses when a branch moved under it, which is the same situation one layer over.
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::DirtyWorktree,
            msg,
        )));
    }
    // Before the hook and before anything is written: a refusal here leaves the repository exactly
    // as it was, which is the whole point of checking at this moment.
    refuse_secrets(conn, root, id)?;
    // The hook runs before anything is written, so a refusal leaves the repository exactly as it
    // was. A hook that ran afterwards could only report a commit that already happened.
    crate::repo::hooks::run(root, "pre-commit", &["commit", id])?;
    let n = store::with_retry(|| repo::commit_one(conn, id))?;
    if n > 0 {
        // A post-commit failure is reported but does not undo the commit: the commit is durable, and
        // rolling it back here would leave the store and the message disagreeing. The error still
        // propagates so a caller knows.
        crate::repo::hooks::run(root, "post-commit", &["commit", id])?;
        // Recorded after the fact with the state it produced, because undo restores an operation's
        // own snapshot and a commit has no earlier hook here. The important part is that `undo` and
        // this agree on the meaning; see `ops::record`.
        ops::record(conn, "commit", Some(id), None)?;
        // The audit record held only what the server decided about requests. A commit is the same
        // kind of fact, and an operator reading the log saw arrivals and nothing about what this
        // machine did with them.
        let branch = current_branch(conn)?;
        crate::support::audit::local::commit(root, &branch, id, "local", n);
        // An attached repository keeps git in step: this commit becomes a commit in `.git`, so
        // `git log`, `git diff` and every tool that reads refs see the work without a separate
        // `git export`. Only objects git has never held are written, which is why one commit costs
        // one commit rather than a full-history export. On stderr: MCP speaks JSON on stdout.
        //
        // The commit above is already durable, so a failure here is reported as what it is - git is
        // behind, the store is not - instead of pretending the commit did not happen.
        if let Some(git_root) = crate::cli::attach::attached_root(root)? {
            let out = crate::cli::git_bridge::write_back(conn, &git_root).map_err(|e| {
                bad(format!(
                    "committed {}, but writing it back to {} failed: {}",
                    id,
                    git_root.display(),
                    e
                ))
            })?;
            let short: String = out.root.chars().take(12).collect();
            eprintln!("git: {} ({} commit(s) written back)", short, out.commits);
        }
    }
    Ok(n)
}

pub fn cmd_changeset_commit(id: Option<&str>) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let id = resolve_commit_id(&conn, id)?;
    let id = id.as_str();
    let n = commit_checked(&conn, &root, id)?;
    if n == 0 {
        println!("changeset {} already committed", id);
    } else {
        let branch = current_branch(&conn)?;
        println!("committed {} on branch {} ({} file(s))", id, branch, n);
    }
    Ok(())
}

/// The pending changesets at or before the position `(at, row)`, in the order they were created.
///
/// The position is a timestamp AND a rowid because a timestamp alone does not identify one changeset.
/// Measured: four changesets created in one second all share `created_at`, and
/// `changeset apply <the second one>` applied all four, printing "applied 4 changeset(s)" while the
/// caller had asked for two. `rowid` is the creation order, and the rest of this file already orders
/// by it.
pub fn pending_up_to(conn: &Connection, at: i64, row: i64) -> ZResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM changesets
         WHERE status = 'pending'
           AND (created_at < ?1 OR (created_at = ?1 AND rowid <= ?2))
         ORDER BY created_at, rowid",
    )?;
    let rows = stmt.query_map(rusqlite::params![at, row], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn cmd_changeset_apply(id: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    // The position of the named changeset, as a timestamp AND a rowid.
    //
    // `created_at <= cutoff` alone was wrong and it was measurable: four changesets created in one
    // second all share a timestamp, so `changeset apply <the second one>` applied all four and printed
    // "applied 4 changeset(s)". The order within a second is `rowid`, which is the order they were
    // created in, and `rowid` is what the rest of this file already orders by.
    let cutoff: Option<(i64, i64)> = conn
        .query_row(
            "SELECT created_at, rowid FROM changesets WHERE id = ?1",
            rusqlite::params![id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?;
    let (cutoff_at, cutoff_row) = cutoff.ok_or_else(|| {
        crate::support::error::Error::not_found(format!("no such changeset: {}", id))
    })?;

    let ids = pending_up_to(&conn, cutoff_at, cutoff_row)?;
    if ids.is_empty() {
        println!("no pending changesets to apply at or before {}", id);
        return Ok(());
    }
    // Each changeset passes the same gate as a single commit. Applying a run of changesets is not a
    // reason to skip the scanner for the ones in the middle.
    let mut total = 0usize;
    for cs in &ids {
        total += commit_checked(&conn, &root, cs)?;
    }
    ops::record(&conn, "changeset apply", Some(id), None)?;
    println!(
        "applied {} changeset(s) up to {} ({} file(s))",
        ids.len(),
        id,
        total
    );
    Ok(())
}

pub fn cmd_changeset_commit_all() -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM changesets WHERE status = 'pending' ORDER BY created_at, rowid",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if ids.is_empty() {
        println!("no pending changesets");
        return Ok(());
    }
    let mut total = 0usize;
    for cs in &ids {
        total += commit_checked(&conn, &root, cs)?;
    }
    ops::record(
        &conn,
        "commit all",
        None,
        Some(&format!("{} changesets", ids.len())),
    )?;
    println!("committed {} changeset(s) ({} file(s))", ids.len(), total);
    Ok(())
}

pub fn cmd_changeset_diff(id: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let msg: Option<String> = conn
        .query_row(
            "SELECT message FROM changesets WHERE id = ?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .optional()?;
    println!(
        "changeset {}: {}",
        id,
        msg.ok_or_else(|| crate::support::error::Error::not_found(format!(
            "no such changeset: {}",
            id
        )))?
    );
    print_renames(&conn, id)?;

    for (path, removed, added) in repo::changeset_diff(&conn, id)? {
        println!("\n--- {}", path);
        for l in &removed {
            println!("-{}", l);
        }
        for l in &added {
            println!("+{}", l);
        }
    }
    Ok(())
}

/// `changeset diff --json`: the same diff a caller can read as a document.
///
/// `changeset diff` had no JSON form while `--help` advertised `--json`, so an agent asking for it got
/// an error document with `code: usage` and no diff - the one shape a caller cannot act on. The text
/// form stays the default; this is the same data, one object per file.
pub fn cmd_changeset_diff_json(id: &str) -> YResultAlias {
    let (_root, conn) = open_repo()?;
    let msg: Option<String> = conn
        .query_row(
            "SELECT message FROM changesets WHERE id = ?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .optional()?;
    let message = msg.ok_or_else(|| {
        crate::support::error::Error::not_found(format!("no such changeset: {}", id))
    })?;
    let files: Vec<Json> = repo::changeset_diff(&conn, id)?
        .into_iter()
        .map(|(path, removed, added)| {
            Json::obj(vec![
                ("path", Json::str(path)),
                (
                    "removed",
                    Json::arr(removed.into_iter().map(Json::str).collect()),
                ),
                (
                    "added",
                    Json::arr(added.into_iter().map(Json::str).collect()),
                ),
            ])
        })
        .collect();
    let count = files.len();
    emit(Json::obj(vec![
        ("schema", Json::str("gesta@1".to_string())),
        ("changeset", Json::str(id.to_string())),
        ("message", Json::str(message)),
        ("files", Json::arr(files)),
        ("changed", Json::int(count as i64)),
    ]));
    Ok(())
}

pub fn cmd_changeset_list() -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let all: Vec<(String, String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT id, message, author, created_at FROM changesets
             WHERE status = 'pending' ORDER BY created_at, rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if all.is_empty() {
        println!("no pending changesets");
        return Ok(());
    }
    for (id, msg, author, ts) in all {
        println!("{:<14} {} {}  {}", id, fmt_ts(ts), author, msg);
    }
    Ok(())
}

/// Print the changeset that holds a git commit.
///
/// Matched on a prefix rather than the whole id: a person reading `git log` has the short form, and
/// asking them to fetch the long one is the reason a lookup gets skipped.
/// The changeset holding the git commit whose id starts with `prefix`.
///
/// Split from the command so a test can call it: `open_repo` reads the working directory, and a test
/// that had to change directory to exercise a lookup would be testing the test.
///
/// The match is an exact prefix, so the input is compared with `substr`, not fed to `LIKE`. A `LIKE`
/// pattern lets `%` and `_` in the input act as wildcards, and `find --commit %` then answers with an
/// arbitrary changeset instead of saying nothing matched. Query errors propagate for the same reason:
/// `.ok()` turned a broken database into "no such commit", which is a different statement.
pub fn changeset_for_commit(conn: &Connection, prefix: &str) -> ZResult<Option<(String, String)>> {
    let len = prefix.chars().count() as i64;
    let row = conn
        .query_row(
            "SELECT id, COALESCE(git_commit, '') FROM changesets
             WHERE git_commit IS NOT NULL AND substr(git_commit, 1, ?1) = ?2
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
            rusqlite::params![len, prefix],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

pub fn cmd_changeset_for_commit(commit: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    match changeset_for_commit(&conn, commit)? {
        Some((id, full)) => println!("{} {}", id, full),
        None => {
            return Err(bad(format!(
                "no changeset holds a commit starting with {}; a commit that arrived by git push is imported only when the push is accepted",
                commit
            )))
        }
    }
    Ok(())
}

pub fn cmd_changeset_json(sub: crate::ChangesetCmd) -> YResultAlias {
    match sub {
        crate::ChangesetCmd::List => {
            let (_root, conn) = open_repo()?;
            let mut stmt = conn.prepare(
                "SELECT id, message, author, created_at FROM changesets
                 WHERE status='pending' ORDER BY created_at, rowid",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(Json::obj(vec![
                    ("id", Json::str(r.get::<_, String>(0)?)),
                    ("message", Json::str(r.get::<_, String>(1)?)),
                    ("author", Json::str(r.get::<_, String>(2)?)),
                    ("created_at", Json::int(r.get::<_, i64>(3)?)),
                ]))
            })?;
            emit(Json::arr(rows.collect::<rusqlite::Result<Vec<_>>>()?));
            Ok(())
        }
        crate::ChangesetCmd::Create {
            message,
            author,
            paths,
            hunks,
            session,
            intent,
            commit,
        } => {
            // JSON is what a program consumes, and a program that asked for `--commit` wants one
            // document for one operation. Committing here rather than telling the caller to run a
            // second command is the whole point of the flag.
            // One command, one document. Running both emitters printed two JSON objects, so a
            // caller that parsed stdout got "Extra data" on the second. The create emitter is told to
            // stay quiet and the commit emitter writes the single answer, because the interesting
            // state after `--commit` is the committed changeset, not the pending one it came from.
            if commit {
                cmd_changeset_create_json(
                    &message,
                    &author,
                    session.as_deref(),
                    intent.as_deref(),
                    &paths,
                    &hunks,
                    Emit::Later,
                )?;
                cmd_changeset_commit_json(None)
            } else {
                cmd_changeset_create_json(
                    &message,
                    &author,
                    session.as_deref(),
                    intent.as_deref(),
                    &paths,
                    &hunks,
                    Emit::Now,
                )
            }
        }
        crate::ChangesetCmd::Commit { id } => cmd_changeset_commit_json(id.as_deref()),
        crate::ChangesetCmd::Diff { id } => cmd_changeset_diff_json(&id),
        // A caller that asked for JSON and got text has a silent failure: it parses nothing and
        // branches on nothing, and the run looks successful. Refuse rather than print prose.
        _other => Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Usage,
            "this subcommand has no JSON form yet: run it without --json and read the text",
        ))),
    }
}

/// Whether `cmd_changeset_create_json` writes the document itself, or stays quiet.
///
/// A `bool` was the whole of this before, and at the call site both spellings read as noise: one
/// caller passed `true` and the other `false`, and nothing in either line said what the value meant.
/// `--commit` runs the create and then the commit emitter, and only the second may write, because a
/// program that parsed stdout got "Extra data" from two documents.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Emit {
    /// This call writes the single document for the command.
    Now,
    /// A later call writes it; say nothing here.
    Later,
}

/// `changeset create --json`: the id and what it took, so a caller can act without parsing text.
fn cmd_changeset_create_json(
    message: &str,
    author: &str,
    session: Option<&str>,
    intent: Option<&str>,
    paths: &[String],
    hunks: &[String],
    emit_now: Emit,
) -> YResultAlias {
    let (root, conn) = open_repo()?;
    let branch = current_branch(&conn)?;
    // The same hook the text path runs. It was missing here, so `changeset create --json` - the form
    // every agent uses, and the base of every bench in this repository - skipped `pre-changeset`
    // entirely while the hook was listed as installed.
    repo::hooks::run(&root, "pre-changeset", &["changeset", &branch])?;
    let made = store::with_retry(|| {
        repo::create_changeset_scoped(&conn, &root, message, author, paths, hunks)
    })?;
    let Some(cs) = made else {
        // Nothing to snapshot is not an error, and a caller still needs a shape to read.
        emit(Json::obj(vec![
            ("changed", Json::Bool(false)),
            ("changeset", Json::Null),
            ("branch", Json::str(branch)),
        ]));
        return Ok(());
    };
    if session.is_some() || intent.is_some() {
        conn.execute(
            "UPDATE changesets SET session = ?1, intent = ?2 WHERE id = ?3",
            rusqlite::params![session, intent, cs.id],
        )?;
    }
    let entries = |v: &[(String, Option<String>, String)]| {
        Json::arr(
            v.iter()
                .map(|(rel, old, _)| {
                    Json::obj(vec![
                        ("path", Json::str(rel.clone())),
                        (
                            "change",
                            Json::str(if old.is_none() { "added" } else { "modified" }),
                        ),
                    ])
                })
                .collect(),
        )
    };
    // With `--commit` the caller emits one document for the whole command, and it is the commit's.
    // Two JSON objects on one stdout is not a document, it is a parse error.
    if emit_now == Emit::Now {
        emit(Json::obj(vec![
            ("changed", Json::Bool(true)),
            ("changeset", Json::str(cs.id.clone())),
            ("branch", Json::str(branch)),
            ("files", entries(&cs.files)),
            (
                "deleted",
                Json::arr(cs.deleted.iter().cloned().map(Json::str).collect()),
            ),
        ]));
    }
    Ok(())
}

/// `changeset commit --json`: how many files moved, and the branch it landed on.
fn cmd_changeset_commit_json(id: Option<&str>) -> YResultAlias {
    let (root, conn) = open_repo()?;
    let id = resolve_commit_id(&conn, id)?;
    let id = id.as_str();
    // The JSON form is the form agents use, so it is the path a credential is most likely to travel.
    // It used to be the one without the scanner.
    let written = commit_checked(&conn, &root, id)?;
    emit(Json::obj(vec![
        ("id", Json::str(id)),
        ("files", Json::int(written as i64)),
        ("already_committed", Json::Bool(written == 0)),
    ]));
    Ok(())
}

pub fn cmd_cherry_pick(source: &str, onto: Option<&str>, author: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let target = match onto {
        Some(b) => b.to_string(),
        None => current_branch(&conn)?,
    };
    let out = repo::cherry_pick(&conn, &root, source, &target, author)?;

    if !out.conflicts.is_empty() {
        println!(
            "cherry-pick stopped: {} file(s) conflict",
            out.conflicts.len()
        );
        for p in &out.conflicts {
            println!("  {}", crate::support::quote::path(p));
        }
        println!("the head is unchanged; their side was written beside each file as .theirs");
        return Err(bad("cherry-pick refused the conflicted paths".to_string()));
    }
    match out.merge_changeset {
        Some(id) => {
            println!("picked {} onto {} as {}", source, target, id);
            Ok(())
        }
        None => {
            println!(
                "nothing to pick: the change is already present on {}",
                target
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod commit_gate_tests {
    use super::*;

    /// A repository with one pending changeset that adds `a.txt`.
    fn repo_with_pending(name: &str) -> (std::path::PathBuf, rusqlite::Connection, String) {
        let d = std::env::temp_dir().join(format!("zf-gate-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::tests::mem_db();
        std::fs::write(d.join("a.txt"), "hello\n").unwrap();

        let cs = crate::repo::create_changeset(&conn, &d, "m", "t")
            .unwrap()
            .expect("a fresh file is a new changeset");
        (d, conn, cs.id)
    }

    /// A hook that always fails, written in whatever the platform can actually execute.
    ///
    /// The first version was `#!/bin/sh` with `exit 7`, which is right on Linux and produced
    /// `%1 is not a valid Win32 application (os error 193)` on Windows, where this test then failed
    /// for a reason that had nothing to do with the commit gate. A test that passes on one platform
    /// has not been run on the other.
    fn always_failing_hook() -> String {
        if cfg!(windows) {
            // A batch file, because cmd.exe is the interpreter Windows always has. The code has to
            // reach the caller the same way `exit 7` does on Unix.
            "@echo off\r\nexit /b 7\r\n".to_string()
        } else {
            "#!/bin/sh\nexit 7\n".to_string()
        }
    }

    #[test]
    fn a_failing_pre_commit_hook_stops_every_commit_path() {
        // #182: only the text form ran the hook. `--json`, `apply`, `commit-all` and `brief --fix`
        // called `commit_one` directly, so a repository could refuse a commit from the shell and
        // accept the same commit from an agent.
        let (d, conn, id) = repo_with_pending("hook");
        crate::repo::hooks::install(&d, "pre-commit", &always_failing_hook()).unwrap();

        let err = commit_checked(&conn, &d, &id).unwrap_err().to_string();
        assert!(
            err.contains('7'),
            "the hook's code must be reported, got {err}"
        );
        let status: String = conn
            .query_row(
                "SELECT status FROM changesets WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "pending",
            "a refused commit must leave the changeset pending"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_changeset_the_tree_moved_past_is_refused() {
        // 0.14.1 answered `committed ... (1 file(s))` here and recorded the bytes from `create`,
        // while the file on disk said something else. The refusal has to leave the history alone.
        let (d, conn, id) = repo_with_pending("stale");
        std::fs::write(d.join("a.txt"), "hello, then goodbye\n").unwrap();

        let err = commit_checked(&conn, &d, &id).unwrap_err().to_string();
        assert!(
            err.contains("a.txt"),
            "the refusal must name the file, got {err}"
        );
        assert!(
            err.contains("no longer matches the working tree"),
            "the refusal must say what happened, got {err}"
        );
        let status: String = conn
            .query_row(
                "SELECT status FROM changesets WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending", "a refused commit leaves it pending");
        let committed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM changesets WHERE status = 'committed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(committed, 0, "nothing may reach the history");

        // Snapshotting again is the documented way out, and it commits.
        let fresh = crate::repo::create_changeset(&conn, &d, "second", "t")
            .unwrap()
            .expect("the edit is a new changeset");
        assert_eq!(commit_checked(&conn, &d, &fresh.id).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_deleted_after_the_snapshot_is_not_refused() {
        // The boundary, deliberate: a path the changeset adds and the disk never had (a changeset
        // written through `POST /v1/changeset`, which carries its own content) is indistinguishable
        // from a file deleted after the snapshot, and refusing that would break every server-side
        // write. So the check compares only files that exist on both sides. Two servers committing
        // 24 changesets each naming a file no CLI ever wrote is the case that found this: the first
        // version of the check refused 24 of 24.
        let (d, conn, id) = repo_with_pending("stale-gone");
        std::fs::remove_file(d.join("a.txt")).unwrap();
        assert_eq!(commit_checked(&conn, &d, &id).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_crlf_file_under_a_text_rule_is_not_refused() {
        // The stale check hashes the file on disk, and the object holds LF because of the rule. A
        // check that hashed the raw bytes called this a change and refused the commit - the very
        // commit the rule exists to make possible. The gate found it (CRLF step) after this test
        // suite had already gone green, so it is pinned here.
        let d = std::env::temp_dir().join(format!("zf-gate-{}-crlf", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        std::fs::write(d.join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
        std::fs::write(d.join("win.txt"), b"one\r\ntwo\r\n").unwrap();
        let conn = crate::store::tests::mem_db();
        let cs = crate::repo::create_changeset(&conn, &d, "crlf", "t")
            .unwrap()
            .expect("a fresh file is a new changeset");
        // Two files: `win.txt` and the `.gitattributes` that made the rule, both new to the store.
        assert_eq!(commit_checked(&conn, &d, &cs.id).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_passing_commit_records_an_audit_line() {
        // The audit log existed for the server's decisions and was written by the text form only.
        // A commit made through any other path left no trace of what this machine did.
        let (d, conn, id) = repo_with_pending("audit");
        let n = commit_checked(&conn, &d, &id).unwrap();
        assert!(n > 0, "the changeset should have committed");
        let log = std::fs::read_to_string(d.join(".gesta/audit.log")).unwrap_or_default();
        assert!(
            log.contains(&id),
            "the commit must appear in the audit log, got {log:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn every_committing_command_goes_through_the_gate() {
        // The point of #182 is not one missing call but four. A check on the source text is the only
        // way to keep a sixth caller from being added later without the gate; the compiler cannot
        // tell `commit_one` from `commit_checked`.
        //
        // The first version of this test skipped every line after the word `commit_checked` appeared,
        // which was on line 100, so it examined almost nothing and passed with the bug put back. It
        // now looks at the body of each function separately: `commit_checked` is the one place
        // allowed to call `commit_one`.
        let src = include_str!("changeset.rs");
        // Only the code above the test module; the test's own source quotes the pattern it looks for.
        let src = &src[..src.find("mod commit_gate_tests").unwrap()];
        let lines: Vec<&str> = src.lines().collect();
        let mut current = String::new();
        let mut depth = 0i32;
        let mut loose: Vec<(usize, String, String)> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if depth == 0 {
                if let Some(rest) = trimmed
                    .strip_prefix("fn ")
                    .or_else(|| trimmed.strip_prefix("pub fn "))
                {
                    current = rest.split('(').next().unwrap_or("").to_string();
                } else if let Some(pos) = trimmed.find(" fn ") {
                    current = trimmed[pos + 4..]
                        .split('(')
                        .next()
                        .unwrap_or("")
                        .to_string();
                }
            }
            if line.contains("repo::commit_one(") && current != "commit_checked" {
                loose.push((i + 1, current.clone(), trimmed.to_string()));
            }
            depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
        }
        assert!(
            loose.is_empty(),
            "a commit path bypasses commit_checked: {loose:?}"
        );
        // And the gate really is the one that runs the five steps.
        let start = src.find("pub(crate) fn commit_checked").unwrap();
        // Up to the doc comment of the next item: brace counting would work too, but this text is
        // short and the boundary is unambiguous.
        let body = &src[start..start + src[start..].find("pub fn cmd_changeset_commit(").unwrap()];
        for step in [
            "refuse_secrets",
            "\"pre-commit\"",
            "repo::commit_one",
            "\"post-commit\"",
            "ops::record",
            "audit::local::commit",
        ] {
            assert!(body.contains(step), "commit_checked must run {step}");
        }
    }
}

#[cfg(test)]
mod find_tests {
    use super::*;

    fn two_commits() -> Connection {
        let conn = crate::store::tests::mem_db();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, branch, git_commit)
             VALUES('cs1', 'first', 'a', 0, 'committed', 'main', 'aaaabbbbccccdddd1111')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, branch, git_commit)
             VALUES('cs2', 'second', 'a', 1, 'committed', 'main', 'bbbbccccddddeeee2222')",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_wildcard_in_the_input_matches_nothing_instead_of_everything() {
        let conn = two_commits();
        // `LIKE '%%'` matched every row, so the command answered with an arbitrary changeset.
        assert_eq!(changeset_for_commit(&conn, "%").unwrap(), None);
        assert_eq!(changeset_for_commit(&conn, "_").unwrap(), None);
        assert_eq!(changeset_for_commit(&conn, "a%b").unwrap(), None);
    }

    #[test]
    fn a_real_prefix_still_finds_its_commit() {
        let conn = two_commits();
        let (id, full) = changeset_for_commit(&conn, "aaaabbbb").unwrap().unwrap();
        assert_eq!(id, "cs1");
        assert_eq!(full, "aaaabbbbccccdddd1111");
        assert_eq!(
            changeset_for_commit(&conn, "aaaabbbbccccdddd1111")
                .unwrap()
                .unwrap()
                .0,
            "cs1"
        );
    }

    #[test]
    fn a_prefix_that_matches_nothing_is_none_not_a_wildcard_hit() {
        let conn = two_commits();
        assert_eq!(changeset_for_commit(&conn, "ffff").unwrap(), None);
    }

    #[test]
    fn the_lookup_is_anchored_at_the_start() {
        let conn = two_commits();
        // `substr(git_commit, 1, n) = prefix` is anchored at the front, so a middle fragment misses.
        assert_eq!(
            changeset_for_commit(&conn, "bbbbcccc").unwrap().unwrap().0,
            "cs2"
        );
        assert_eq!(changeset_for_commit(&conn, "ccccdddd").unwrap(), None);
    }
    /// The reason a tree that was just written into can still be "nothing to snapshot".
    ///
    /// Measured before this: a fresh repository holding only `node_modules/pkg/index.js` answered
    /// `nothing to snapshot: working tree matches branch main`, which is true and tells the caller
    /// nothing they can act on. The skip was in a trailing note on a different command.
    #[test]
    fn a_skip_by_convention_is_named_in_the_refusal() {
        let e = create_outcome(
            "main",
            SnapshotOutcome::Nothing(vec!["node_modules".to_string()]),
        )
        .expect_err("nothing to snapshot must not report success")
        .to_string();
        assert!(e.contains("node_modules"), "{e}");
        assert!(
            e.contains("--path"),
            "the message must name the way out: {e}"
        );
        assert!(e.contains("was not read"), "{e}");

        // Two directories read as English, not as a list with the wrong verb.
        let two = create_outcome(
            "main",
            SnapshotOutcome::Nothing(vec!["node_modules".to_string(), "target".to_string()]),
        )
        .expect_err("nothing to snapshot must not report success")
        .to_string();
        assert!(two.contains("were not read"), "{two}");
    }

    #[test]
    fn a_create_with_nothing_to_snapshot_reports_failure() {
        // #338: a `create` that snapshotted nothing used to print a note and exit 0. Twenty parallel
        // `create` + `commit-all` pairs reported forty successes and left two changesets. Measured on
        // the bug: 18, 0 and 16 of twenty creates reported failure once the status was fixed,
        // matching 2, 20 and 4 changesets in the log.
        //
        // `create_outcome` is the decision the command makes, called here directly: the command opens
        // the repository from the working directory, which a test process cannot change safely.
        let e = create_outcome("main", SnapshotOutcome::Nothing(Vec::new()))
            .expect_err("nothing to snapshot must not report success");
        assert!(
            e.to_string().contains("nothing to snapshot"),
            "the message must still say what happened, got: {e}"
        );
        assert!(
            e.to_string().contains("main"),
            "and which branch it matched, got: {e}"
        );

        // The control: a snapshot that produced a changeset is a success, so the guard cannot pass by
        // refusing every call.
        create_outcome("main", SnapshotOutcome::Created("cs1234".to_string()))
            .expect("a created changeset must be reported as success");
    }

    #[test]
    fn a_real_repository_with_no_change_yields_no_snapshot() {
        // The condition `create_outcome` reports on, produced by the real snapshot function rather
        // than asserted about a value this test made up.
        let dir = std::env::temp_dir().join(format!("gesta-cs-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "one", "alice")
            .unwrap()
            .expect("a written file is something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();

        let nothing =
            crate::repo::create_changeset_scoped(&conn, &dir, "nothing", "alice", &[], &[])
                .unwrap();
        assert!(
            nothing.is_none(),
            "the tree matches the branch, so there is nothing to snapshot"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changeset_can_record_one_hunk_and_leave_the_other_on_disk() {
        // The two edits in one file, one of them named with `--hunk`, driven through the same
        // functions the CLI calls. Three things have to hold at once: the committed bytes carry only
        // the named edit, the checkout still carries both, and the guard that refuses a snapshot the
        // disk moved past does not fire on the file it was told to cut.
        let dir = std::env::temp_dir().join(format!("gesta-cs-hunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        std::fs::write(dir.join("f.txt"), "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();
        let base = crate::repo::create_changeset(&conn, &dir, "base", "alice")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &base.id).unwrap();

        let both = "one\ntwo changed\nthree\nfour\nfive\nsix changed\n";
        std::fs::write(dir.join("f.txt"), both).unwrap();
        let cs = crate::repo::create_changeset_scoped(
            &conn,
            &dir,
            "first hunk only",
            "alice",
            &[],
            &["f.txt:1".to_string()],
        )
        .unwrap()
        .expect("a named hunk is a change");
        commit_checked(&conn, &dir, &cs.id).expect("a partial stage is exactly what this records");

        let committed = crate::repo::committed_tree(&conn, "main").unwrap();
        let text = crate::store::get_object(&conn, &committed["f.txt"]).unwrap();
        assert_eq!(text, "one\ntwo changed\nthree\nfour\nfive\nsix\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            both,
            "the hunk nobody named has to stay on disk"
        );

        // The hunk left out is still a pending change, and naming it records the rest.
        let rest = crate::repo::create_changeset_scoped(
            &conn,
            &dir,
            "the other hunk",
            "alice",
            &[],
            &["f.txt:1".to_string()],
        )
        .unwrap()
        .expect("the hunk left out is still a change");
        commit_checked(&conn, &dir, &rest.id).unwrap();
        let committed = crate::repo::committed_tree(&conn, "main").unwrap();
        assert_eq!(
            crate::store::get_object(&conn, &committed["f.txt"]).unwrap(),
            both
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crlf_checkout_stages_the_stored_bytes_not_the_carriage_returns() {
        // Objects hold LF. Reading the body raw made the diff see every line as changed, and the
        // splice then dropped a carriage return from each line it copied, so the blob disagreed with
        // a plain commit of the same file. This holds the two paths to the same bytes.
        let dir = std::env::temp_dir().join(format!("gesta-cs-hunk-crlf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        std::fs::write(dir.join("f.txt"), b"a\r\nb\r\nc\r\n").unwrap();
        let made = crate::repo::create_changeset(&conn, &dir, "base", "alice")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &made.id).unwrap();

        std::fs::write(dir.join("f.txt"), b"a\r\nB\r\nc\r\nD\r\n").unwrap();
        let cs = crate::repo::create_changeset_scoped(
            &conn,
            &dir,
            "one edit",
            "alice",
            &[],
            &["f.txt:1".to_string()],
        )
        .unwrap()
        .expect("the edits are changes");
        assert_eq!(cs.files.len(), 1, "a CRLF body is not every line changed");
        commit_checked(&conn, &dir, &cs.id).unwrap();

        let committed = crate::repo::committed_tree(&conn, "main").unwrap();
        assert_eq!(
            crate::store::get_object(&conn, &committed["f.txt"]).unwrap(),
            "a\nB\nc\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "a\r\nB\r\nc\r\nD\r\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hunk_number_past_the_end_is_refused_before_anything_is_recorded() {
        let dir = std::env::temp_dir().join(format!("gesta-cs-hunk-oob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        std::fs::write(dir.join("f.txt"), "a\nb\n").unwrap();
        let made = crate::repo::create_changeset(&conn, &dir, "base", "alice")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &made.id).unwrap();
        std::fs::write(dir.join("f.txt"), "a\nB\n").unwrap();

        let err = match crate::repo::create_changeset_scoped(
            &conn,
            &dir,
            "too far",
            "alice",
            &[],
            &["f.txt:2".to_string()],
        ) {
            Ok(_) => panic!("a hunk past the end has to be refused"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("has 1 hunks and --hunk names 2"),
            "the refusal has to say what exists: {err}"
        );
        let pending: i64 = conn
            .query_row(
                "SELECT count(*) FROM changesets WHERE status = 'pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            pending, 0,
            "a refused spec must not leave a changeset behind"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn applying_one_changeset_takes_only_the_ones_before_it() {
        // Measured through the CLI: four changesets created in the same second all share
        // `created_at`, and `changeset apply <the second one>` applied all four and printed
        // "applied 4 changeset(s)". The caller asked for two.
        //
        // The fixture forces the shared timestamp rather than hoping the four creations land in one
        // second, because a test that only fails when two clocks agree is a test that passes on a
        // fast machine for the wrong reason.
        let conn = crate::store::tests::mem_db();
        crate::store::migrate(&conn).unwrap();
        let mut ids = Vec::new();
        for n in 0..4 {
            conn.execute(
                "INSERT INTO changesets (id, message, author, created_at, status, parent, branch)
                 VALUES (?1, ?2, 't', 1000, 'pending', NULL, 'main')",
                rusqlite::params![format!("cs{}", n), format!("c{}", n)],
            )
            .unwrap();
            ids.push(format!("cs{}", n));
        }

        let picked = pending_up_to(&conn, 1000, 2).unwrap();
        assert_eq!(
            picked,
            vec![ids[0].clone(), ids[1].clone()],
            "the second changeset has to bring exactly the two at or before it, not the whole second"
        );

        // And the whole history is still reachable from a position past the last one.
        let all = pending_up_to(&conn, 1000, 4).unwrap();
        assert_eq!(
            all.len(),
            4,
            "a position past the last row still names all four"
        );
    }
}
