//! The branch commands.

use super::*;
use crate::store::gc;

/// What the repository does have, for an error that just said what it does not.
///
/// A message that names the missing value and stops leaves the reader guessing whether they
/// typed it wrong or never made it. Listing what exists answers that in the same line.
fn branch_names(conn: &rusqlite::Connection) -> String {
    let mut stmt = match conn.prepare("SELECT name FROM branches ORDER BY name LIMIT 8") {
        Ok(s) => s,
        Err(_) => return String::new(),
    };
    let names: Vec<String> = match stmt.query_map([], |r| r.get::<_, String>(0)) {
        Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
        Err(_) => return String::new(),
    };
    if names.is_empty() {
        return "; no branches yet, create one with `gesta branch create <name>`".to_string();
    }
    format!("; known branches: {}", names.join(", "))
}

/// What creating a branch did, so the text and JSON forms describe the same event.
pub struct BranchCreated {
    pub name: String,
    pub from: String,
    pub head: Option<String>,
    /// False when the branch was already there. A create that is already satisfied is not an error,
    /// which is the same answer the text form gave and the reason this is a field rather than an
    /// `Err`.
    pub created: bool,
}

/// Refuse a name no storage format can carry: empty, or holding a control character.
///
/// A branch name is one line and must survive every place it is written (#282). It lives in
/// `branches.name`, travels as a bundle record, becomes `refs/heads/<name>` in a pkt-line, and is
/// printed by `ls_refs`. A name carrying a newline is representable in SQLite and in none of those -
/// and in the bundle format it is an injection: the second line is read back as a record of the
/// attacker's choosing.
///
/// This is a function rather than a block inside `branch_create` because `branch_create` was
/// documented as "the one door every writer goes through" and is not: `apply_bundle_opts`
/// (`transport/remote.rs`) writes `branches.name` straight from a decoded bundle (#439). Two doors,
/// one rule, one place to keep it.
///
/// Control characters are the whole rule rather than a list, because `\n`, `\r` and `\t` all break a
/// tab-separated record the same way, and git's own `refs/heads` rules refuse the rest of C0 anyway.
pub fn check_branch_name(name: &str) -> ZResult<()> {
    if name.is_empty() {
        return Err(bad("a branch needs a name".to_string()));
    }
    if let Some(c) = name.chars().find(|c| c.is_control()) {
        return Err(bad(format!(
            "branch name {:?} holds the control character {:?}; a branch name is a single line \
             of text, and the bundle, ref and pkt-line formats cannot carry this one",
            name, c
        )));
    }
    Ok(())
}

pub fn branch_create(conn: &Connection, name: &str, from: &str) -> ZResult<BranchCreated> {
    // A branch name is one line and must survive every place it is written (#282).
    //
    // It is stored in `branches.name`, sent as a bundle record, written into a pkt-line as
    // `refs/heads/<name>`, and printed by `ls_refs`. A name carrying a newline is representable in
    // SQLite but not in any of those formats, and in the bundle format it is an injection: the
    // second line is read back as a record of the attacker's choosing. Refused where the branch is
    // created, which is the one door every writer goes through - the CLI, the HTTP create route,
    // and anybody calling this directly.
    //
    // Control characters are the whole rule rather than a list, because `\n`, `\r` and `\t` all
    // break a tab-separated record the same way, and git's own `refs/heads` rules refuse the rest
    // of C0 anyway.
    check_branch_name(name)?;
    let exists: Option<String> = conn
        .query_row(
            "SELECT name FROM branches WHERE name = ?1",
            rusqlite::params![name],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(BranchCreated {
            name: name.to_string(),
            from: from.to_string(),
            head: branch_head(conn, name)?,
            created: false,
        });
    }
    let head = branch_head(conn, from)?;
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, ?2, ?3, ?4)",
        rusqlite::params![name, head, now(), from],
    )?;
    // A new branch points at the same changeset, so it starts with the same committed tree. Without
    // this the branch reads as an empty tree until its first commit, and `status` on it reports
    // every file as new.
    //
    // It inherits the source branch's tree rather than building one. Building was the 10.4 s, and
    // inheriting is the whole point of naming a tree instead of copying it: the two branches hold the
    // same name, so they hold the same rows. `refresh_branch_tree` is the fallback for a source that
    // has no tree yet, which is a store upgraded from before the column existed.
    let inherited: Option<String> = conn
        .query_row(
            "SELECT tree_id FROM branches WHERE name = ?1",
            rusqlite::params![from],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    match inherited {
        Some(tree) => {
            conn.execute(
                "UPDATE branches SET tree_id = ?2 WHERE name = ?1",
                rusqlite::params![name, &tree],
            )?;
        }
        None => {
            crate::store::refresh_branch_tree(conn, name)?;
        }
    }
    ops::record(conn, "branch create", Some(name), Some(from))?;
    Ok(BranchCreated {
        name: name.to_string(),
        from: from.to_string(),
        head,
        created: true,
    })
}

pub fn cmd_branch_create(name: &str, from: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let out = branch_create(&conn, name, from)?;
    if !out.created {
        println!("branch {} already exists", out.name);
        return Ok(());
    }
    println!(
        "created branch {} from {} at {}",
        out.name,
        out.from,
        out.head.unwrap_or_else(|| "(empty)".into())
    );
    Ok(())
}

pub fn cmd_branch_list() -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let cur = current_branch(&conn)?;
    let all: Vec<(String, Option<String>, i64)> = {
        let mut stmt =
            conn.prepare("SELECT name, head, created_at FROM branches ORDER BY created_at")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, head, ts) in all {
        let mark = if name == cur { "*" } else { " " };
        match head {
            Some(h) => println!("{} {:<16} head={} created={}", mark, name, h, fmt_ts(ts)),
            None => println!("{} {:<16} (empty)      created={}", mark, name, fmt_ts(ts)),
        }
    }
    Ok(())
}

/// What switching a branch did.
pub struct BranchSwitched {
    pub current: String,
    pub previous: Option<String>,
    pub head: Option<String>,
    pub written: usize,
    pub removed: usize,
}

pub fn branch_switch(
    conn: &rusqlite::Connection,
    root: &Path,
    name: &str,
) -> ZResult<BranchSwitched> {
    let previous = crate::store::current_branch(conn).ok();
    let target = branch_head(conn, name)?;

    // Switching to the branch already checked out is a no-op. The old path went through
    // `restore_worktree`, which rewrites the tree from the head and silently discarded every
    // uncommitted edit in the working tree.
    if previous.as_deref() == Some(name) {
        return Ok(BranchSwitched {
            current: name.to_string(),
            previous,
            head: target,
            written: 0,
            removed: 0,
        });
    }

    // Refuse before touching the disk when the switch would overwrite or remove a path the user
    // changed. `git checkout` does the same; the old path wrote the target tree over an untracked
    // file and reported success, which loses that file with no copy anywhere.
    let current_tree: std::collections::HashSet<String> = match &previous {
        Some(branch) => match branch_head(conn, branch)? {
            Some(head) => crate::store::tree_at(conn, &head)?
                .into_iter()
                .map(|(path, _hash)| path)
                .collect(),
            None => Default::default(),
        },
        None => Default::default(),
    };
    let target_tree: std::collections::HashSet<String> = match &target {
        Some(head) => crate::store::tree_at(conn, head)?
            .into_iter()
            .map(|(path, _hash)| path)
            .collect(),
        None => Default::default(),
    };
    let landing = match &previous {
        Some(branch) => repo::diff_worktree(conn, root, branch)?,
        None => return Err(bad("no current branch: run `gesta init` first".to_string())),
    };
    let mut risky: Vec<String> = Vec::new();
    for path in landing.added {
        if target_tree.contains(&path) {
            risky.push(path);
        }
    }
    for path in landing.modified {
        if current_tree.contains(&path) || target_tree.contains(&path) {
            risky.push(path);
        }
    }
    for path in landing.deleted {
        if target_tree.contains(&path) {
            risky.push(path);
        }
    }
    risky.sort();
    risky.dedup();
    if !risky.is_empty() {
        let shown: Vec<String> = risky.iter().take(5).cloned().collect();
        let more = if risky.len() > shown.len() {
            format!(" and {} more", risky.len() - shown.len())
        } else {
            String::new()
        };
        return Err(bad(format!(
            "refusing to switch to {}: uncommitted changes to {}{} would be overwritten or removed. \
             Commit them, stash them, or run `gesta restore .` to discard them first.",
            name,
            shown.join(", "),
            more
        )));
    }

    // Seed removal scope before restore. Roll the temporary checkpoint back if restore fails, so a
    // failed switch leaves both branch metadata and checkout bookkeeping unchanged.
    let target_checkout_key = format!("checkout_head:{name}");
    let old_target_checkout = crate::store::get_state(conn, &target_checkout_key)?;
    let previous_head = match previous.as_deref() {
        Some(branch) => branch_head(conn, branch)?.unwrap_or_default(),
        None => String::new(),
    };
    set_state(conn, &target_checkout_key, &previous_head)?;
    let (written, removed) = match repo::restore_worktree(conn, root, name) {
        Ok(result) => result,
        Err(error) => {
            match old_target_checkout {
                Some(value) => set_state(conn, &target_checkout_key, &value)?,
                None => {
                    conn.execute(
                        "DELETE FROM repo_state WHERE key = ?1",
                        [&target_checkout_key],
                    )?;
                }
            }
            return Err(error);
        }
    };
    set_state(conn, "current_branch", name)?;
    ops::record(conn, "branch switch", Some(name), None)?;
    // After the tree has moved, so a hook that rebuilds something sees the files it is rebuilding
    // from. A hook that ran before the checkout would read the branch it is leaving.
    repo::hooks::run(root, "post-checkout", &["branch", name])?;
    Ok(BranchSwitched {
        current: name.to_string(),
        previous,
        head: target,
        written,
        removed,
    })
}

pub fn cmd_branch_switch(name: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let out = branch_switch(&conn, &root, name)?;
    println!(
        "switched to branch {} ({} file(s) materialised, {} removed, head {})",
        out.current,
        out.written,
        out.removed,
        out.head.unwrap_or_else(|| "(empty)".into())
    );
    Ok(())
}

/// What deleting a branch did. `head` is the changeset it pointed at, so a caller can name what it
/// removed after the branch is gone.
pub struct BranchDeleted {
    pub name: String,
    pub head: Option<String>,
    pub deleted: bool,
    /// Changesets no reference could reach, deleted before the object sweep.
    pub pruned: u64,
}

pub fn branch_delete(
    conn: &rusqlite::Connection,
    root: &Path,
    name: &str,
) -> ZResult<BranchDeleted> {
    let cur = current_branch(conn)?;
    if name == cur {
        return Err(bad(format!(
            "cannot delete the branch you are on ({})",
            name
        )));
    }
    if branch_head(conn, name).is_err() {
        return Err(bad(format!(
            "no such branch: {}{}",
            name,
            branch_names(conn)
        )));
    }
    // A linked worktree checks this branch out in its own directory. Deleting the branch leaves that
    // directory holding a marker for a branch that no longer exists, and the next command there reads
    // a branch that is gone with no warning at the moment the damage is done. Refusing names the path.
    let holders: Vec<String> = crate::repo::worktree::list(conn, root)?
        .into_iter()
        .filter(|w| w.branch == name && w.path != root)
        .map(|w| w.path.display().to_string())
        .collect();
    if !holders.is_empty() {
        return Err(bad(format!(
            "cannot delete {}: checked out in {}; remove that worktree first with `gesta worktree remove <path>`",
            name,
            holders.join(", ")
        )));
    }
    let head = branch_head(conn, name)?;
    conn.execute(
        "DELETE FROM branches WHERE name = ?1",
        rusqlite::params![name],
    )?;
    // The derived tree goes with the branch. Leaving it behind would make a
    // branch created later under the same name start with a stale tree.
    conn.execute(
        "DELETE FROM branch_tree WHERE branch = ?1",
        rusqlite::params![name],
    )?;
    // The commits this branch alone held are rows `gc` still treats as reachable, so the object sweep
    // would keep every body they name. Prune the history first, then sweep what it released.
    let pruned = crate::store::prune_unreachable_history(conn)?;
    ops::record(conn, "branch delete", Some(name), None)?;
    // A failed sweep leaves garbage, not wrong data; the branch is already gone.
    let _ = gc(conn);
    Ok(BranchDeleted {
        name: name.to_string(),
        head,
        deleted: true,
        pruned,
    })
}

pub fn cmd_branch_delete(name: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let out = branch_delete(&conn, &_root, name)?;
    if out.pruned > 0 {
        println!(
            "deleted branch {} ({} changeset(s) reclaimed)",
            out.name, out.pruned
        );
    } else {
        println!("deleted branch {}", out.name);
    }
    Ok(())
}

/// What protecting a branch did.
pub struct BranchProtected {
    pub name: String,
    pub protected: bool,
}

pub fn branch_protect(conn: &Connection, name: &str, unset: bool) -> ZResult<BranchProtected> {
    if crate::store::branch_head(conn, name).is_err() {
        return Err(bad(format!(
            "no such branch: {}{}",
            name,
            branch_names(conn)
        )));
    }
    if !crate::support::approval::set_protected(conn, name, !unset)? {
        return Err(bad(format!("no such branch: {}", name)));
    }
    let protected = !unset;
    Ok(BranchProtected {
        name: name.to_string(),
        protected,
    })
}

pub fn cmd_branch_protect(name: &str, unset: bool) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let out = branch_protect(&conn, name, unset)?;
    if unset {
        println!(
            "{} is no longer protected; a push to it needs no approval",
            out.name
        );
    } else {
        println!(
            "{} is protected: a push to it now needs a sign-off from a credential other than the one pushing",
            out.name
        );
        println!("sign off a changeset with: gesta changeset approve <id> --by <reviewer>");
    }
    Ok(())
}

pub fn cmd_approve(id: &str, by: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    // `optional()?` then a targeted not-found, not `map_err(|_| ...)`: the old form turned every
    // failure - a locked database, a missing column - into "no such changeset", so a caller whose
    // store could not be read was told their changeset did not exist.
    let branch: String = conn
        .query_row(
            "SELECT COALESCE(branch, 'main') FROM changesets WHERE id = ?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| bad(format!("no such changeset: {}", id)))?;
    crate::support::approval::approve(&conn, id, &branch, by)?;
    // A sign-off is the event a protected branch turns on, so it is exactly as worth a line as a
    // refused request.
    crate::support::audit::local::approve(&root, id, by, &branch);
    let signers = crate::support::approval::approvers(&conn, id)?;
    println!(
        "{} approved by {} (approvals: {})",
        id,
        by,
        signers.join(", ")
    );
    if crate::support::approval::is_protected(&conn, &branch)? && signers.len() == 1 {
        // Worth saying here rather than at the push: a single approval is enough only if the pusher
        // is a different credential, and that is the thing people get wrong.
        println!(
            "note: {} is protected, so this approval counts only for a push from a different credential than {}",
            branch, by
        );
    }
    Ok(())
}

/// Show who signed off on a changeset.
pub fn cmd_approvals(id: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let signers = crate::support::approval::approvers(&conn, id)?;
    if signers.is_empty() {
        println!("{} has no approvals", id);
        return Ok(());
    }
    println!("{} approved by:", id);
    for s in signers {
        println!("  {}", s);
    }
    Ok(())
}

/// Perform a merge and record it, whichever front end asked (#332).
///
/// `pre-land` and `ops::record` used to live only in the text form. The JSON form went straight to
/// `repo::merge_branch`, so the hook a repository had installed never fired when an agent merged, and
/// agents are the callers that use `--json` most. The audit trail had no `merge` row either. What
/// reached the on-disk history was the same in both, so the difference stayed invisible until
/// somebody checked whether the guard had run.
///
/// One function rather than two copies of the sequence: the bug was two copies drifting, and a third
/// caller would drift the same way.
fn merge_and_record(
    root: &std::path::Path,
    conn: &rusqlite::Connection,
    source: &str,
    target: &str,
    author: &str,
    strategy: repo::merge_apply::Strategy,
) -> ZResult<repo::MergeOutcome> {
    // A `branch merge` is a landing: the change stops being private here. `pre-land` used to run only
    // on the review queue's path through `land_branch`, so a repository that installed the hook and
    // merged directly never had it fire - the guard was listed as installed and did nothing.
    repo::hooks::run(root, "pre-land", &[source, target])?;
    let out = store::with_retry(|| {
        repo::merge_apply::merge_branch_with(conn, root, source, target, author, strategy)
    })?;
    // Recorded only when something landed. A conflicted merge moved nothing and a no-op merge changed
    // nothing, and an audit row for either would say a landing happened when it did not.
    if !out.applied.is_empty() {
        ops::record(conn, "merge", out.merge_changeset.as_deref(), Some(source))?;
    }
    Ok(out)
}

/// Print the conflicts of a merge attempt as JSON.
pub fn cmd_branch_merge_json(
    source: &str,
    target: &str,
    author: &str,
    strategy: repo::merge_apply::Strategy,
) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let out = merge_and_record(&root, &conn, source, target, author, strategy)?;
    emit(crate::support::json::Json::obj(vec![
        (
            "merged",
            crate::support::json::Json::Bool(out.merge_changeset.is_some()),
        ),
        (
            "changeset",
            out.merge_changeset
                .clone()
                .map(crate::support::json::Json::str)
                .unwrap_or(crate::support::json::Json::Null),
        ),
        (
            "applied",
            crate::support::json::Json::arr(
                out.applied
                    .iter()
                    .cloned()
                    .map(crate::support::json::Json::str)
                    .collect(),
            ),
        ),
        (
            "conflicts",
            crate::repo::conflict::reports_to_json(&out.reports),
        ),
    ]));
    // A conflicted merge is still a failure for a script, so keep the exit code.
    if out.merge_changeset.is_none() && !out.reports.is_empty() {
        return Err(bad("merge produced conflicts"));
    }
    Ok(())
}

/// Report the conflicts of a merge without performing it (dry run).
///
/// An agent asks this first, decides how to resolve, then writes its answer.
pub fn cmd_merge_preview(source: &str, target: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let out = repo::merge_preview(&conn, &root, source, target)?;
    emit(crate::repo::conflict::reports_to_json(&out));
    Ok(())
}

/// Resolve a conflicted merge region by region on stdin, then land the merge changeset.
pub fn cmd_resolve(source: &str, target: &str, author: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let first = crate::repo::merge_apply::merge_branch(&conn, &root, source, target, author)?;
    if first.conflicts.is_empty() {
        println!("merge {} into {} had no conflicts", source, target);
        return Ok(());
    }
    let mut resolutions = std::collections::HashMap::new();
    for report in &first.reports {
        eprintln!("\n{}", report.path);
        let mut choices = Vec::new();
        for (i, region) in report.regions.iter().enumerate() {
            eprintln!("-- region {} --", i + 1);
            for line in &region.context_before {
                eprintln!("  {line}");
            }
            eprintln!(" ours:");
            for line in &region.ours {
                eprintln!("   - {line}");
            }
            eprintln!(" theirs:");
            for line in &region.theirs {
                eprintln!("   + {line}");
            }
            for line in &region.context_after {
                eprintln!("  {line}");
            }
            eprint!("use ours or theirs? [o/t] ");
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            choices.push(match answer.trim().to_ascii_lowercase().as_str() {
                "t" | "theirs" => false,
                "o" | "ours" => true,
                other => {
                    return Err(bad(format!(
                        "expected o or t, got {other:?}; nothing was landed"
                    )))
                }
            });
        }
        resolutions.insert(
            report.path.clone(),
            crate::repo::conflict::resolve_markers(&report.merged, &choices),
        );
    }
    let out = crate::repo::merge_apply::merge_branch_with_resolutions(
        &conn,
        &root,
        source,
        target,
        author,
        crate::repo::merge_apply::Strategy::Merge,
        &resolutions,
    )?;
    if !out.conflicts.is_empty() {
        return Err(bad(format!(
            "merge still has {} unresolved file(s): {}",
            out.conflicts.len(),
            out.conflicts.join(", ")
        )));
    }
    match out.merge_changeset {
        Some(id) => println!("landed merge {} into {} as {}", source, target, id),
        None => println!("merge {} into {} changed nothing", source, target),
    }
    Ok(())
}

pub fn cmd_branch_merge(
    source: &str,
    target: &str,
    author: &str,
    strategy: repo::merge_apply::Strategy,
) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let out = merge_and_record(&root, &conn, source, target, author, strategy)?;

    if !out.conflicts.is_empty() {
        eprintln!(
            "merge stopped: {} conflicted file(s). Nothing was committed and the head did not move.",
            out.conflicts.len()
        );
        for c in &out.conflicts {
            eprintln!("  conflict: {} (their version saved as {}.theirs)", c, c);
        }
        eprintln!("\nResolve the files, then commit the result with 'changeset create'.");
        return Err(bad("merge produced conflicts"));
    }

    if out.applied.is_empty() {
        println!(
            "nothing to merge: {} has no changesets {} lacks",
            source, target
        );
        return Ok(());
    }
    println!(
        "merged {} into {}: {} changeset(s)",
        source,
        target,
        out.applied.len()
    );
    for id in &out.applied {
        println!("  {}", id);
    }
    Ok(())
}

/// What info on a branch returned.
pub struct BranchInfo {
    pub name: String,
    pub created_at: i64,
    pub from: Option<String>,
    pub head: Option<String>,
    pub changesets: usize,
    pub protected: bool,
}

pub fn branch_info(conn: &Connection, name: &str) -> ZResult<BranchInfo> {
    let (head, ts, from): (Option<String>, i64, Option<String>) = conn
        .query_row(
            "SELECT head, created_at, from_branch FROM branches WHERE name = ?1",
            rusqlite::params![name],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(|_| bad(format!("no such branch: {}{}", name, branch_names(conn))))?;

    Ok(BranchInfo {
        name: name.to_string(),
        created_at: ts,
        from,
        head,
        changesets: reachable_from(conn, name)?.len(),
        protected: crate::support::approval::is_protected(conn, name)?,
    })
}

pub fn cmd_branch_info(name: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let out = branch_info(&conn, name)?;
    println!("branch:      {}", out.name);
    println!("created:     {}", fmt_ts(out.created_at));
    println!("from:        {}", out.from.unwrap_or_else(|| "-".into()));
    println!(
        "head:        {}",
        out.head.clone().unwrap_or_else(|| "(empty)".into())
    );
    println!("changesets:  {}", out.changesets);
    println!("protected:   {}", out.protected);
    Ok(())
}

pub fn cmd_branch_json(sub: crate::BranchCmd) -> YResultAlias {
    let (root, conn) = open_repo()?;
    match sub {
        crate::BranchCmd::List => {
            let cur = current_branch(&conn)?;
            let mut stmt =
                conn.prepare("SELECT name, head, created_at FROM branches ORDER BY name")?;
            let rows = stmt.query_map([], |r| {
                Ok(Json::obj(vec![
                    ("name", Json::str(r.get::<_, String>(0)?)),
                    (
                        "head",
                        r.get::<_, Option<String>>(1)?
                            .map(Json::str)
                            .unwrap_or(Json::Null),
                    ),
                    ("created_at", Json::int(r.get::<_, i64>(2)?)),
                ]))
            })?;
            let list = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            emit(Json::obj(vec![
                ("current", Json::str(cur)),
                ("branches", Json::arr(list)),
            ]));
            Ok(())
        }
        // Every branch subcommand answers JSON now, including the ones that write. A mutation under
        // `--json` used to run and print text, so a script that asked for JSON got prose it had to
        // parse - and the argument for "scripting a mutation was never the point" does not survive
        // contact with a CI job that creates a branch and reads the result.
        crate::BranchCmd::Create { name, from } => {
            let name = need_name(
                "branch create needs a name",
                "gesta branch create feature",
                name,
            )?;
            let out = branch_create(&conn, &name, &from)?;
            emit(Json::obj(vec![
                ("schema", Json::str("gesta@1")),
                ("name", Json::str(out.name)),
                ("from", Json::str(out.from)),
                ("head", out.head.map(Json::str).unwrap_or(Json::Null)),
                ("created", Json::Bool(out.created)),
            ]));
            Ok(())
        }
        crate::BranchCmd::Switch { name } => {
            let name = need_name(
                "branch switch needs a name; `gesta branch list` names them",
                "gesta branch switch feature",
                name,
            )?;
            let out = branch_switch(&conn, &root, &name)?;
            emit(Json::obj(vec![
                ("schema", Json::str("gesta@1")),
                ("current", Json::str(out.current)),
                (
                    "previous",
                    out.previous.map(Json::str).unwrap_or(Json::Null),
                ),
                ("head", out.head.map(Json::str).unwrap_or(Json::Null)),
            ]));
            Ok(())
        }
        crate::BranchCmd::Delete { name } => {
            let name = need_name(
                "branch delete needs a name; `gesta branch list` names them",
                "gesta branch delete feature",
                name,
            )?;
            let out = branch_delete(&conn, &root, &name)?;
            emit(Json::obj(vec![
                ("schema", Json::str("gesta@1")),
                ("name", Json::str(out.name)),
                ("deleted", Json::Bool(out.deleted)),
                ("pruned", Json::int(out.pruned as i64)),
                ("head", out.head.map(Json::str).unwrap_or(Json::Null)),
            ]));
            Ok(())
        }
        crate::BranchCmd::Info { name } => {
            let name = need_name(
                "branch info needs a name; `gesta branch list` names them",
                "gesta branch info main",
                name,
            )?;
            let out = branch_info(&conn, &name)?;
            emit(Json::obj(vec![
                ("schema", Json::str("gesta@1")),
                ("name", Json::str(out.name)),
                ("created_at", Json::int(out.created_at)),
                ("from", out.from.map(Json::str).unwrap_or(Json::Null)),
                ("head", out.head.map(Json::str).unwrap_or(Json::Null)),
                ("changesets", Json::int(out.changesets as i64)),
                ("protected", Json::Bool(out.protected)),
            ]));
            Ok(())
        }
        crate::BranchCmd::Protect { name, unset } => {
            let out = branch_protect(&conn, &name, unset)?;
            emit(Json::obj(vec![
                ("schema", Json::str("gesta@1")),
                ("name", Json::str(out.name)),
                ("protected", Json::Bool(out.protected)),
            ]));
            Ok(())
        }
        crate::BranchCmd::Merge {
            source,
            target,
            author,
            strategy,
        } => {
            let source = need_name(
                "branch merge needs the branch to merge",
                "gesta branch merge feature --target main",
                source,
            )?;
            let strategy = repo::merge_apply::Strategy::from_flag(strategy.as_deref())?;
            cmd_branch_merge_json(&source, &target, &author, strategy)?;
            Ok(())
        }
        crate::BranchCmd::Conflicts { source, target } => cmd_merge_preview(&source, &target),
    }
}

/// A branch name is required, and clap's message for a missing one says only that a token is absent.
fn need_name(what: &str, example: &str, got: Option<String>) -> ZResult<String> {
    got.ok_or_else(|| bad(format!("{what}, for example `{example}`")))
}

// Text-mode dispatch for the subcommands JSON mode does not cover. Keeping it
// here means `main.rs` does not need to know which subcommands have a JSON form.
pub fn dispatch_branch_text(sub: crate::BranchCmd) -> ZResult<()> {
    // A branch name is the one thing every one of these needs, and clap's message for a missing
    // one says only that a token is absent. Each refusal names the shape and, where it helps, the
    // command that lists what exists: a typo is the common case.
    let need = |what: &str, example: &str, got: Option<String>| -> ZResult<String> {
        got.ok_or_else(|| bad(format!("{what}, for example `{example}`")))
    };
    match sub {
        crate::BranchCmd::Create { name, from } => {
            let name = need(
                "branch create needs a name",
                "gesta branch create feature",
                name,
            )?;
            cmd_branch_create(&name, &from)
        }
        crate::BranchCmd::List => cmd_branch_list(),
        crate::BranchCmd::Switch { name } => {
            let name = need(
                "branch switch needs a name; `gesta branch list` names them",
                "gesta branch switch feature",
                name,
            )?;
            cmd_branch_switch(&name)
        }
        crate::BranchCmd::Delete { name } => {
            let name = need(
                "branch delete needs a name; `gesta branch list` names them",
                "gesta branch delete feature",
                name,
            )?;
            cmd_branch_delete(&name)
        }
        crate::BranchCmd::Merge {
            source,
            target,
            author,
            strategy,
        } => {
            let source = need(
                "branch merge needs the branch to merge",
                "gesta branch merge feature --target main",
                source,
            )?;
            let strategy = repo::merge_apply::Strategy::from_flag(strategy.as_deref())?;
            cmd_branch_merge(&source, &target, &author, strategy)
        }
        crate::BranchCmd::Info { name } => {
            let name = need(
                "branch info needs a name; `gesta branch list` names them",
                "gesta branch info main",
                name,
            )?;
            cmd_branch_info(&name)
        }
        crate::BranchCmd::Protect { name, unset } => cmd_branch_protect(&name, unset),
        crate::BranchCmd::Conflicts { source, target } => cmd_merge_preview(&source, &target),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::{commit_one, create_changeset};
    use crate::store::{init_schema, migrate, put_object};
    use std::path::PathBuf;

    fn a_repo(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gesta-merge-json-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        init_schema(&conn).unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        dir
    }

    /// One changeset on `main` holding a single file, with the file on disk too.
    fn first_commit(conn: &rusqlite::Connection, dir: &std::path::Path, body: &str) {
        let h = put_object(conn, body).unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('c1','base','a',1,'pending',NULL,'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('c1','f.txt',NULL,?1)",
            rusqlite::params![h],
        )
        .unwrap();
        commit_one(conn, "c1").unwrap();
        std::fs::write(dir.join("f.txt"), body).unwrap();
    }

    /// A `feat` branch one commit ahead of `main`, so merging it fast-forwards.
    fn feat_ahead(conn: &rusqlite::Connection, dir: &std::path::Path) {
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('feat','c1',1,'main')",
            [],
        )
        .unwrap();
        std::fs::write(dir.join("f.txt"), "A,B\n").unwrap();
        let cs = create_changeset(conn, dir, "feat", "t").unwrap().unwrap();
        commit_one(conn, &cs.id).unwrap();
        // `create_changeset` works on the checked-out branch, which is `main`, so the fork is stated
        // afterwards and both trees are refreshed through the store. Writing a branch head with raw
        // SQL leaves `branch_tree` describing the wrong commit, which is the failure mode #96 fixed.
        conn.execute(
            "UPDATE branches SET head = ?1 WHERE name = 'feat'",
            rusqlite::params![cs.id],
        )
        .unwrap();
        conn.execute("UPDATE branches SET head = 'c1' WHERE name = 'main'", [])
            .unwrap();
        crate::store::refresh_branch_tree(conn, "feat").unwrap();
        crate::store::refresh_branch_tree(conn, "main").unwrap();
        std::fs::write(dir.join("f.txt"), "A\n").unwrap();
    }

    /// A `pre-land` hook that always fails, in the shape each platform can actually execute.
    ///
    /// A marker file was the first attempt and it failed on the Windows job: `#!/bin/sh` is not a
    /// program there, so the hook produced nothing and the test could not tell "did not run" from
    /// "ran and could not write". A hook that exits non-zero is observable without any file: if it
    /// ran, the merge must refuse.
    fn failing_hook() -> String {
        if cfg!(windows) {
            "@echo off\r\nexit /b 7\r\n".to_string()
        } else {
            "#!/bin/sh\nexit 7\n".to_string()
        }
    }

    /// Install the failing hook through `hooks::install`, which owns the file name per platform.
    ///
    /// Writing `.gesta/hooks/pre-land` by hand worked on Linux and failed on the Windows job: there a
    /// hook is `pre-land.cmd`, because Windows decides how to run a file by its extension and `cmd /C`
    /// will not execute an extensionless script. The test was creating a file the runner never looks
    /// at, so the hook silently did not run and the merge went through.
    fn install_failing_pre_land(dir: &std::path::Path) {
        crate::repo::hooks::install(dir, "pre-land", &failing_hook())
            .expect("a pre-land hook must install");
    }

    #[test]
    fn deleting_a_branch_reclaims_its_unique_history() {
        // A branch's commits are rows, and `gc` treated every committed changeset as reachable, so
        // deleting the branch reclaimed nothing. The prune runs before the sweep.
        let dir = a_repo("reclaim");
        let conn = crate::store::open_db(&dir).unwrap();
        first_commit(&conn, &dir, "A\n");
        feat_ahead(&conn, &dir);
        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            before, 2,
            "the fixture must have a commit only feat reaches"
        );

        let out = branch_delete(&conn, &dir, "feat").unwrap();
        assert_eq!(out.pruned, 1, "the feat-only changeset must be pruned");
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, 1, "only main's changeset may remain");
        let versions: i64 = conn
            .query_row("SELECT COUNT(*) FROM file_versions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            versions, 1,
            "the pruned changeset's file version must go too"
        );
        let objects: i64 = conn
            .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(objects, 1, "the pruned body must be collected");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_merge_via_json_runs_the_pre_land_hook() {
        // #332: the JSON path called repo::merge_branch directly and skipped the `pre-land` hook the
        // text form ran, so a repository that installed the guard had it fire on one front end and
        // not the other - and `--json` is the front end an agent uses.
        //
        // The assertion is the refusal, not a marker file: a failing hook must stop the merge. If the
        // hook never ran, the merge succeeds, which is exactly the bug.
        let dir = a_repo("hook");
        let conn = crate::store::open_db(&dir).unwrap();
        first_commit(&conn, &dir, "A\n");
        feat_ahead(&conn, &dir);
        install_failing_pre_land(&dir);

        let head_before = crate::store::branch_head(&conn, "main").unwrap();
        let err = merge_and_record(
            &dir,
            &conn,
            "feat",
            "main",
            "t",
            repo::merge_apply::Strategy::Merge,
        )
        .err()
        .unwrap_or_else(|| {
            panic!(
                "a failing pre-land hook must stop the merge; the branch still moved to {:?}",
                crate::store::branch_head(&conn, "main").unwrap()
            )
        });
        let msg = err.to_string();
        assert!(
            msg.contains("hook") || msg.contains("pre-land") || msg.contains("7"),
            "the refusal must come from the hook, not somewhere else: {msg}"
        );
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap(),
            head_before,
            "a refused merge must not move the branch"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_merge_via_json_records_an_ops_row() {
        // #332: the same path never called ops::record, so a landing through `--json` left no row in
        // the operations log while the identical text-form merge did.
        let dir = a_repo("ops");
        let conn = crate::store::open_db(&dir).unwrap();
        first_commit(&conn, &dir, "A\n");
        feat_ahead(&conn, &dir);

        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM operations", [], |r| r.get(0))
            .unwrap();

        let out = merge_and_record(
            &dir,
            &conn,
            "feat",
            "main",
            "t",
            repo::merge_apply::Strategy::Merge,
        )
        .unwrap();
        assert!(
            !out.applied.is_empty(),
            "the merge must have applied something"
        );

        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM operations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, before + 1, "the merge must add exactly one ops row");

        let (kind, target, detail): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT kind, target, detail FROM operations ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kind, "merge", "the row must be a merge");
        assert_eq!(
            target,
            out.merge_changeset.clone(),
            "the changeset recorded must be the one the merge made"
        );
        assert_eq!(
            detail.as_deref(),
            Some("feat"),
            "the source branch must be recorded"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_restore_does_not_switch_the_current_branch() {
        let dir = a_repo("switch-restore-fail");
        let conn = crate::store::open_db(&dir).unwrap();
        first_commit(&conn, &dir, "MAIN\n");
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('broken','bad-head',2,'main')",
            [],
        )
        .unwrap();

        assert!(branch_switch(&conn, &dir, "broken").is_err());
        assert_eq!(
            crate::store::current_branch(&conn).unwrap(),
            "main",
            "a failed restore must not change the checked-out branch"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "MAIN\n",
            "a failure before the restore starts must leave the worktree intact"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_to_a_branch_without_checkout_record_keeps_untracked_files() {
        let dir = a_repo("switch-first-checkout");
        let conn = crate::store::open_db(&dir).unwrap();
        first_commit(&conn, &dir, "MAIN\n");
        crate::store::set_state(&conn, "checkout_head:main", "c1").unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('target','c1',2,'main')",
            [],
        )
        .unwrap();
        std::fs::write(dir.join("user.txt"), "USER DATA\n").unwrap();

        branch_switch(&conn, &dir, "target").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("user.txt")).unwrap(),
            "USER DATA\n",
            "a first checkout must not remove unrelated user files"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_later_object_does_not_partially_restore_a_branch() {
        let dir = a_repo("switch-partial-restore");
        let conn = crate::store::open_db(&dir).unwrap();
        first_commit(&conn, &dir, "MAIN\n");
        let first = crate::store::put_object(&conn, "FIRST\n").unwrap();
        let broken = crate::store::put_object(&conn, "SECOND\n").unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('target','two',2,'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('two','two files','a',2,'committed','c1','target')",
            [],
        )
        .unwrap();
        for (path, hash) in [("a.txt", &first), ("z.txt", &broken)] {
            conn.execute(
                "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES('two',?1,NULL,?2)",
                rusqlite::params![path, hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES(?1,1,?2,'two',2)",
                rusqlite::params![path, hash],
            )
            .unwrap();
        }
        conn.execute(
            "DELETE FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            rusqlite::params![broken],
        )
        .unwrap();

        assert!(branch_switch(&conn, &dir, "target").is_err());
        assert!(
            !dir.join("a.txt").exists(),
            "preflight must prevent partial writes"
        );
        assert_eq!(crate::store::current_branch(&conn).unwrap(), "main");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_switch_refuses_to_overwrite_an_untracked_file() {
        // `b.txt` exists only on `side`. On `main` the user has an untracked file at the same path.
        // Switching used to write the side blob over it and report success; the user's bytes were
        // gone with no copy anywhere.
        let dir = a_repo("switch-untracked");
        let conn = crate::store::open_db(&dir).unwrap();
        first_commit(&conn, &dir, "A\n");
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','c1',1,'main')",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "side").unwrap();
        std::fs::write(dir.join("b.txt"), "SIDE\n").unwrap();
        let side = create_changeset(&conn, &dir, "side", "t").unwrap().unwrap();
        commit_one(&conn, &side.id).unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        crate::store::refresh_branch_tree(&conn, "main").unwrap();
        crate::store::refresh_branch_tree(&conn, "side").unwrap();
        std::fs::write(dir.join("b.txt"), "USER DATA\n").unwrap();

        let err = match branch_switch(&conn, &dir, "side") {
            Ok(_) => panic!("the switch must refuse"),
            Err(e) => e,
        };
        assert!(
            format!("{err}").contains("uncommitted changes"),
            "the refusal must say why: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("b.txt")).unwrap(),
            "USER DATA\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
