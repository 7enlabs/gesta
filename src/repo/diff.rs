use super::*;

/// Diff two changesets (or a changeset against its first parent).
pub fn changeset_diff(conn: &Connection, id: &str) -> ZResult<Vec<FileDiff>> {
    let parent: Option<String> = conn
        .query_row(
            "SELECT parent FROM changesets WHERE id = ?1",
            params![id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();

    let files: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, old_hash, new_hash FROM changeset_files
             WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt
            .query_map(params![id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mut out = Vec::new();
    for (path, _old, new) in files {
        let old_text = match &parent {
            Some(p) => match hash_at_point(conn, &path, p)? {
                Some(h) => get_object(conn, &h)?,
                None => String::new(),
            },
            None => String::new(),
        };
        let new_text = match new {
            Some(h) => get_object(conn, &h)?,
            None => String::new(),
        };
        let hunks = diff_hunks(&old_text, &new_text);
        let a: Vec<&str> = old_text.lines().collect();
        let b: Vec<&str> = new_text.lines().collect();
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for h in hunks {
            for l in &a[h.old_start..h.old_start + h.old_len] {
                removed.push(l.to_string());
            }
            for l in &b[h.new_start..h.new_start + h.new_len] {
                added.push(l.to_string());
            }
        }
        out.push((path, removed, added));
    }
    Ok(out)
}

/// Write a committed file back to disk.
pub fn checkout_file(
    conn: &Connection,
    root: &Path,
    rel: &str,
    changeset: Option<&str>,
) -> ZResult<usize> {
    let hash = match changeset {
        Some(cs) => hash_at_point(conn, rel, cs)?
            .ok_or_else(|| bad(format!("{} not tracked as of changeset {}", rel, cs)))?,
        None => {
            let branch = current_branch(conn)?;
            latest_hash(conn, rel, &branch)?
                .ok_or_else(|| bad(format!("no committed version of {}", rel)))?
        }
    };

    let content = crate::store::get_object_bytes(conn, &hash)?;
    // The same decision every other writer makes. A checkout that ignores `eol` writes a file the
    // next scan immediately reports as modified, which reads as if the checkout failed.
    let attrs = crate::support::attributes::Rules::load(root);
    let content = crate::support::attributes::plan_for(&attrs, rel).checked_out(&content);
    let len = content.len();
    safe_write::write_safe(root, rel, &content)?;
    Ok(len)
}

/// The full file tree as of `changeset`: for every path reachable from it, the
/// content decided by the most recent changeset that touched it. A path whose
/// last touch was a deletion is absent from the result.
///
/// `changeset_files` is the authority here, not `file_versions`: it records the
/// new hash of every touch, including deletions as `new_hash IS NULL`, so one
/// ranked scan answers the whole tree.
/// Every path on `branch` with its committed hash, in one query.
pub fn committed_tree(
    conn: &Connection,
    branch: &str,
) -> ZResult<std::collections::HashMap<String, String>> {
    // Read the maintained table. Rebuilding from the whole history cost about
    // 2 ms on a 2000 file repository, on every `status` and every `diff`.
    //
    // Sized from the table's own count. Growing a hundred thousand entries by doubling rehashes every
    // string it already holds, and this map is built on every status and every diff.
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM branch_tree WHERE branch = ?1",
            params![branch],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut out = std::collections::HashMap::with_capacity(n.max(0) as usize);
    let mut stmt = conn.prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1")?;
    let rows = stmt.query_map(params![branch], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for r in rows {
        let (p, h) = r?;
        out.insert(p, h);
    }

    if out.is_empty() {
        // A repository created before this table existed, or a branch written by
        // an older build. Rebuild once and keep it, so the slow path runs at most
        // one time per branch.
        if let Some(head) = branch_head(conn, branch)? {
            let files = crate::store::tree_at(conn, &head)?;
            let tx = conn.unchecked_transaction()?;
            {
                let mut ins = tx.prepare(
                    "INSERT OR REPLACE INTO branch_tree(branch, path, hash) VALUES(?1, ?2, ?3)",
                )?;
                for (path, hash) in &files {
                    ins.execute(params![branch, path, hash])?;
                }
            }
            tx.commit()?;
            for (path, hash) in files {
                out.insert(path, hash);
            }
        }
    }
    Ok(out)
}

/// Write every file of `branch` to disk. Used after a push and after a clone so
/// the working tree never lags behind the branch head.
/// The file `path` names inside `root`, refusing anything that would land outside it.
///
/// The tree entries and bundle paths that reach the writers here arrived from data, and `Path::join`
/// does not sanitise: an absolute value discards the root. A snapshot entry of `/etc/cron.d/x` was
/// written outside the repository with the bundle's content, and the same `root.join(path)` followed
/// by `fs::write` was in `materialise`, `restore_worktree` and the clone's snapshot restore, reached
/// by `pull` and `clone` after a remote chose the paths.
pub(super) fn target_inside(root: &Path, path: &str) -> ZResult<std::path::PathBuf> {
    if !crate::support::paths::is_repo_relative(path) {
        return Err(bad(format!(
            "a tree entry names {} which is not inside the repository (absolute, or climbing out)",
            path
        )));
    }
    Ok(root.join(path))
}

/// Record which head the working tree now describes.
///
/// `status` needs this to tell a file the user removed from one that was never on this disk: both are
/// in the branch and missing from the drive, and only the tree the disk was written from says which
/// (#342). Every path that puts files on disk calls this once the writes are done, so a crash partway
/// leaves the previous value rather than claiming a tree that is half written.
pub(super) fn record_checkout(conn: &Connection, branch: &str) -> ZResult<()> {
    let head = branch_head(conn, branch)?.unwrap_or_default();
    crate::store::set_state(conn, &format!("checkout_head:{branch}"), &head)
}

pub fn materialise(conn: &Connection, root: &Path, branch: &str) -> ZResult<usize> {
    // An empty branch is a tree with no paths, not a reason to do nothing. Returning early here
    // left every file the repository had tracked sitting on disk after an `undo` moved the head
    // back to the first changeset's parent, and `status` then reported all of them as new files,
    // which reads as if the undo had not happened.
    let files: Vec<(String, String)> = match branch_head(conn, branch)? {
        Some(head) => crate::store::tree_at(conn, &head)?,
        None => Vec::new(),
    };

    // A path that the tree no longer names has to leave the disk, or the working tree keeps
    // a file the head says was deleted. Redo showed this: the head moved forward past a
    // deletion and the file stayed, and `status` then reported it as a new file, which looks
    // like the deletion never happened.
    //
    // Only files the repository knows about are removed. Anything else on disk is the
    // user's, including ignored build output, and deleting it would be far worse than the
    // untidiness this avoids.
    let wanted: HashSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    let known: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT path FROM file_versions
             UNION SELECT DISTINCT path FROM changeset_files",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for path in known {
        if wanted.contains(path.as_str()) {
            continue;
        }
        // A path the tree no longer names still came from the tree, so it gets the same rule.
        let Ok(target) = target_inside(root, &path) else {
            continue;
        };
        if target.is_file() {
            let _ = fs::remove_file(&target);
        }
        // An empty directory left behind by the removal is noise, not data.
        if let Some(dir) = target.parent() {
            if dir != root {
                let _ = fs::remove_dir(dir);
            }
        }
    }

    // The rules are read once for the whole write. A checkout that ignores them leaves a Windows
    // tree with LF endings the editor then rewrites, so the next commit touches every line.
    record_checkout(conn, branch)?;

    let attrs = crate::support::attributes::Rules::load(root);
    for (path, hash) in &files {
        // Bytes, not text: a binary file is stored raw and is not valid UTF-8, and asking for
        // it as a string refused the whole materialise with a message about encoding.
        let content = crate::store::get_object_bytes(conn, hash)?;
        // The line ending the working tree wants, which is not always the one the object holds.
        let plan = crate::support::attributes::plan_for(&attrs, path);
        let content = plan.checked_out(&content);
        let _target = target_inside(root, path)?;
        safe_write::write_safe(root, path, &content)?;
    }
    Ok(files.len())
}
