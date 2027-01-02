use super::*;

#[cfg(unix)]
fn restore_mode(path: &Path, mode: &str) -> ZResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let execute = match mode {
        "100644" => 0,
        "100755" => 0o111,
        _ => return Ok(()),
    };
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode((permissions.mode() & !0o111) | execute);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn restore_mode(_path: &Path, _mode: &str) -> ZResult<()> {
    Ok(())
}

fn restore_files(
    conn: &Connection,
    root: &Path,
    files: &[(String, String, String)],
    attrs: &crate::support::attributes::Rules,
) -> ZResult<usize> {
    let mut written = 0usize;
    for (path, hash, mode) in files {
        let content = crate::store::get_object_bytes(conn, hash)?;
        let plan = crate::support::attributes::plan_for(attrs, path);
        let content = plan.checked_out(&content);
        let target = target_inside(root, path)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }

        // A tracked symlink is written as a symlink, never written through (#334).
        //
        // `fs::write` followed whatever the path pointed at, so checking out a repository could
        // overwrite any file the user could write: a committed link to `/tmp/victim.txt` made
        // `gesta checkout .` put the link text into that file. The store was already correct - a
        // link is mode 120000 and its blob is the target path, same as git - and only the write path
        // was wrong.
        //
        // `remove_file` first because creating a symlink where one already exists fails, and because
        // the existing entry may be a regular file left by an older build. Removing it touches the
        // directory entry only; the link target is never opened.
        if mode == "120000" {
            let link_text = String::from_utf8_lossy(&content).to_string();
            if let Some(bad_char) = strip_control(&link_text) {
                return Err(bad(format!(
                    "refusing to create symlink {:?}: its target {:?} holds a control character, \
                     which no checkout writes",
                    path, bad_char
                )));
            }
            match std::fs::symlink_metadata(&target) {
                Ok(_) => {
                    std::fs::remove_file(&target)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            make_symlink(&link_text, &target)?;
            written += 1;
            continue;
        }

        // A path that is a symlink on disk is not written through either. The committed entry here
        // is a regular file, so the link is stale and is replaced rather than followed.
        if let Ok(md) = std::fs::symlink_metadata(&target) {
            if md.file_type().is_symlink() {
                std::fs::remove_file(&target)?;
            } else if super::diff::already_holds(&target, &content) {
                // The bytes already match. Rewriting them changes the mtime and makes a pull look
                // like it touched every file; `materialise` has skipped this for years and checkout
                // did not. The count is writes, not files examined.
                restore_mode(&target, mode)?;
                continue;
            }
        }
        // `write_safe` rather than `fs::write`: the final component was handled just above, but a
        // symlinked PARENT was passed straight through, because `create_dir_all` follows one and the
        // plain write then lands wherever it pointed (#433). A repository that once had a symlink at
        // `a` and later has a directory `a/` is enough - no attacker, just normal evolution, with the
        // leftover link still on disk when the checkout runs.
        crate::support::safe_write::write_safe(root, path, &content)?;
        restore_mode(&target, mode)?;
        written += 1;
    }
    Ok(written)
}

fn preflight_restore(
    conn: &Connection,
    root: &Path,
    files: &[(String, String, String)],
) -> ZResult<()> {
    for (path, hash, _mode) in files {
        // Read every object before the first filesystem mutation. Otherwise a missing or corrupt
        // later object leaves earlier files written and makes branch switching non-atomic.
        crate::store::get_object_bytes(conn, hash)?;
        let target = target_inside(root, path)?;
        let mut parent = target.parent();
        while let Some(dir) = parent {
            match fs::symlink_metadata(dir) {
                Ok(meta) if !meta.file_type().is_dir() => {
                    return Err(bad(format!(
                        "refusing restore: {} has a non-directory parent {}",
                        path,
                        dir.strip_prefix(root).unwrap_or(dir).display()
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            if dir == root {
                break;
            }
            parent = dir.parent();
        }
    }
    Ok(())
}

/// Restore every tracked file of `branch` to its committed content, and remove
/// tracked files that should not exist. Untracked files are left alone.
///
/// When `branch` has no head (empty branch), the working tree must be emptied of everything
/// tracked by the CURRENT checkout. Otherwise switching from a populated branch to an empty one
/// leaves the old files behind as "untracked", and a later merge into the empty branch sees them
/// as uncommitted edits and refuses.
pub fn restore_worktree(conn: &Connection, root: &Path, branch: &str) -> ZResult<(usize, usize)> {
    let head = branch_head(conn, branch)?;
    if let Some(ref changeset) = head {
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM changesets WHERE id = ?1",
            [changeset],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(bad(format!(
                "branch {} points to missing changeset {}",
                branch, changeset
            )));
        }
    }

    // An empty branch is a tree with no paths, not a reason to return before the removal loop.
    // The early return left every tracked file on disk when a checkout moved to an empty branch,
    // and `status` then reported them as new files.
    //
    // The tree at `head` is the newest version of every path reachable from it, not just the paths
    // that `head` itself touched. Reading file_versions for the head changeset alone loses every
    // file added by an earlier changeset.
    let files = match branch_head(conn, branch)? {
        Some(head) => crate::store::tree_at_with_mode(conn, &head)?,
        None => Vec::new(),
    };
    preflight_restore(conn, root, &files)?;

    let attrs = crate::support::attributes::Rules::load(root);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    let written = if files.len() < 256 || workers <= 1 {
        restore_files(conn, root, &files, &attrs)?
    } else {
        // Each worker gets its own read-only connection: reading objects through one connection
        // serialised the checkout, and a tree's paths are disjoint files.
        let chunk = files.len().div_ceil(workers);
        let results: Vec<Result<usize, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = files
                .chunks(chunk)
                .map(|part| {
                    let attrs = &attrs;
                    scope.spawn(move || -> Result<usize, String> {
                        let reader =
                            crate::store::open_db_read_only(root).map_err(|e| e.to_string())?;
                        restore_files(&reader, root, part, attrs).map_err(|e| e.to_string())
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("checkout worker panicked".to_string()))
                })
                .collect()
        });
        let mut total = 0usize;
        for result in results {
            total += result.map_err(bad)?;
        }
        total
    };

    // Tracked on an older changeset but gone from this one: delete it.
    let present: std::collections::HashSet<&String> = files.iter().map(|(p, _, _)| p).collect();
    let mut removed = 0usize;
    // The same rule as `materialise`: remove what this checkout held, not every path any branch
    // ever held. Otherwise a `restore .` on `main` deletes an untracked file whose name appears only
    // in another branch's history.
    let all: Vec<String> = match super::diff::disk_paths(conn, branch)? {
        Some(paths) => paths.into_iter().collect(),
        None => {
            let mut all_stmt = conn.prepare("SELECT DISTINCT path FROM file_versions")?;
            let rows: Vec<String> = all_stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        }
    };
    for path in all {
        if !present.contains(&path) {
            let Ok(target) = target_inside(root, &path) else {
                continue;
            };
            if crate::support::paths::is_removable_entry(&target) {
                fs::remove_file(&target)?;
                removed += 1;
            }
        }
    }
    record_checkout(conn, branch)?;
    Ok((written, removed))
}

/// Write the working tree to match a changeset, whichever branch it belongs to.
///
/// `restore_worktree` takes a branch name and reads that branch's head. A submodule pin is a
/// changeset, and asking it to resolve as a branch name gives `no such branch: cs...` - true, and
/// about the wrong thing. This resolves the id directly.
pub fn restore_at_changeset(conn: &Connection, root: &Path, changeset: &str) -> ZResult<usize> {
    let exists: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM changesets WHERE id = ?1",
        [changeset],
        |r| r.get(0),
    )?;
    if !exists {
        return Err(bad(format!("changeset {} does not exist", changeset)));
    }
    let files = crate::store::tree_at_with_mode(conn, changeset)?;
    let attrs = crate::support::attributes::Rules::load(root);
    let mut written = 0usize;
    for (path, hash, mode) in &files {
        let content = crate::store::get_object_bytes(conn, hash)?;
        let plan = crate::support::attributes::plan_for(&attrs, path);
        let content = plan.checked_out(&content);
        // `target_inside`, not `root.join` (#275). A tree entry is data, and a hostile one can name
        // `../../etc/passwd` or an absolute path; `root.join` accepts both and hands the result to
        // `write_safe`, which blocks symlinks and nothing else. `materialise` and `restore_worktree`
        // already check; these two paths were the ones that did not.
        let target = target_inside(root, path)?;
        // A tracked symlink is a link, not a file holding its target's name. `restore_files` has
        // done this since #334; this path - the one a submodule pin and a bisect checkout use -
        // still wrote the link text into a regular file, so restoring such a changeset turned a
        // link into a file and the next `status` showed it as a local change.
        if mode == "120000" {
            let link_text = String::from_utf8_lossy(&content).to_string();
            if let Some(bad_char) = strip_control(&link_text) {
                return Err(bad(format!(
                    "refusing to create symlink {:?}: its target {:?} holds a control character, \
                     which no checkout writes",
                    path, bad_char
                )));
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            match std::fs::symlink_metadata(&target) {
                Ok(_) => {
                    std::fs::remove_file(&target)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            make_symlink(&link_text, &target)?;
            written += 1;
            continue;
        }
        safe_write::write_safe(root, path, &content)?;
        restore_mode(&target, mode)?;
        written += 1;
    }
    // A path tracked at some point but absent from this tree has to go, or the checkout is a union
    // of two versions rather than the one asked for.
    let present: std::collections::HashSet<&String> = files.iter().map(|(p, _, _)| p).collect();
    let mut all_stmt = conn.prepare("SELECT DISTINCT path FROM file_versions")?;
    let all: Vec<String> = all_stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for path in all {
        if present.contains(&path) {
            continue;
        }
        // A delete path is a write path with worse consequences (#275): `root.join` on
        // `../../somebody-el ses-file` removed a file outside the repository, and the raw `remove_file`
        // had no symlink check either. A path that cannot be placed inside the repository is skipped
        // rather than deleted, because refusing the whole restore would leave the tree half-written and
        // the offending entry is never one the user typed.
        let Ok(target) = target_inside(root, &path) else {
            continue;
        };
        if crate::support::paths::is_removable_entry(&target) {
            fs::remove_file(&target)?;
        }
    }
    // The disk now describes `changeset`, which is not a branch head, so no branch's tree describes
    // it. Clearing the record means a missing path is called deleted, which is the honest answer:
    // nothing here can tell the two apart (#342).
    if let Ok(branch) = current_branch(conn) {
        crate::store::set_state(conn, &format!("checkout_head:{branch}"), "")?;
    }
    Ok(written)
}
