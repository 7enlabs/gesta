//! Creating a changeset and committing it.
//!
//! Split out of `repo/mod.rs` (#379). A changeset is a proposal: paths with new content, paths
//! removed, nothing written to a branch yet. `commit_one` turns one into history, and it is the
//! only place that both writes objects and moves a branch head.

use super::*;

/// A newly created changeset.
pub struct NewChangeset {
    pub id: String,
    pub files: Vec<(String, Option<String>, String)>,
    pub deleted: Vec<String>,
}

/// One path in a snapshot: path, old hash, new hash, the text to store, file mode.
///
/// The text field is `Option<String>`: `None` means the bytes were already written to the store from
/// the file itself (the binary arm does that, because a binary body is not text), `Some(text)` means
/// there is text to store - and `Some("")` is a REAL empty text file, whose object is the empty blob
/// and whose `new_hash` names it.
///
/// Collapsing the two into `String` is what re-created #343 as #452: the binary arm answered `""`,
/// the insert stored it as well, and every repository holding a binary file carried an unreferenced
/// empty blob. A named type rather than a five-tuple, so the distinction survives the next refactor
/// that moves this code between files.
type SnapshotChange = (String, Option<String>, String, Option<String>, String);

pub fn create_changeset(
    conn: &Connection,
    root: &Path,
    message: &str,
    author: &str,
) -> ZResult<Option<NewChangeset>> {
    create_changeset_scoped(conn, root, message, author, &[], &[])
}

/// `create_changeset`, optionally limited to a set of paths.
///
/// A snapshot of the whole tree is one writer's answer. Two agents working in one checkout need
/// theirs separated, or each records the other's files under its own name. A path matches when it is
/// the path, or when it is a parent of it, so naming a directory covers what is under it.
pub fn create_changeset_scoped(
    conn: &Connection,
    root: &Path,
    message: &str,
    author: &str,
    paths: &[String],
    hunks: &[String],
) -> ZResult<Option<NewChangeset>> {
    let mut wanted: Vec<String> = Vec::with_capacity(paths.len());
    for raw in paths {
        let mut p = raw.trim().replace('\\', "/");
        p = p.trim_start_matches("./").trim_end_matches('/').to_string();
        if p.is_empty() {
            continue;
        }
        if std::path::Path::new(&p).is_absolute() {
            // macOS has `/var -> /private/var`; the repository root reported by the OS is the
            // canonical one while the caller typed the path through the symlink. Canonicalise both
            // sides before comparing, rather than calling a path inside the repository "outside".
            let abs = std::fs::canonicalize(&p).unwrap_or_else(|_| std::path::PathBuf::from(&p));
            let root_abs = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            match abs.strip_prefix(&root_abs) {
                Ok(rest) => p = rest.to_string_lossy().replace('\\', "/"),
                Err(_) => {
                    return Err(bad(format!(
                        "path {} is outside the repository {}",
                        raw,
                        root.display()
                    )))
                }
            }
        }
        if p.is_empty() {
            continue;
        }
        // A named path lands in `Path::join` and in a prefix comparison, and `..` climbs out of the
        // repository through both. It was accepted and then matched nothing, so `--path ../x` read
        // as "nothing to snapshot" - a silent no-op where the caller asked for something the tool
        // cannot do. Refused at the boundary instead.
        if !crate::support::paths::is_repo_relative(&p) {
            return Err(bad(format!(
                "path {} is not a repository-relative path: name a file inside the repository, \
                 without '..' or a leading '/'",
                raw
            )));
        }
        wanted.push(p);
    }
    // A hunk names a path as well, so the scan has to visit that path: a file nobody listed in
    // `paths` is filtered out below, and the staged bytes would be dropped with it.
    for path in crate::repo::stage::parse_specs(hunks)?.keys() {
        let p = path
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if p.is_empty() {
            continue;
        }
        // A hunk spec names a path the same way `--path` does, so it goes through the same check.
        if !crate::support::paths::is_repo_relative(&p) {
            return Err(bad(format!(
                "hunk path {} is not a repository-relative path: name a file inside the \
                 repository, without '..' or a leading '/'",
                path
            )));
        }
        if !wanted.contains(&p) {
            wanted.push(p);
        }
    }
    let in_scope = |rel: &str| -> bool {
        if wanted.is_empty() {
            return true;
        }
        wanted
            .iter()
            .any(|w| rel == w || rel.starts_with(&format!("{w}/")) || w.is_empty())
    };
    let branch = current_branch(conn)?;
    let rules = load_ignore_rules(root, conn)?;
    let scope = crate::store::sparse::SparseScope::load(conn)?;
    // A named path overrides the sparse scope. The scope says which files a *scan* reads, and its
    // purpose is to skip work nobody asked for; `--path` is somebody asking for one file by name.
    // Applying both meant `changeset create x --path a.txt` answered "nothing to snapshot: working
    // tree matches branch main" for a file the caller had edited and named, with no way forward
    // except `sparse clear` - and the message named no reason, because a scope skip is not a
    // convention-directory skip.
    let admit = |rel: &str| -> bool {
        if wanted.is_empty() {
            scope.contains(rel)
        } else {
            true
        }
    };

    let mut changes: Vec<SnapshotChange> = Vec::new();
    let mut deleted: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // One tree lookup for the whole snapshot, not one per file.
    let committed = committed_tree(conn, &branch)?;
    // A mode is not content, so the hash map above cannot answer whether a file stayed the same.
    // The modes live beside `branch_tree` and are updated by the same commit that moves the head;
    // this is a single table read, not a walk through the branch's history.
    let committed_modes = crate::store::branch_modes(conn, &branch)?;
    // The bytes of the hunks that were named, built once before the walk. A path absent from this
    // map is recorded as it stands on disk, which is the whole-file behaviour.
    let staged = crate::repo::stage::build(conn, root, &branch, hunks)?;

    let attrs = crate::support::attributes::Rules::load(root);
    // A running watcher already recorded which paths changed since the last full scan. Its journal
    // is exact for file events, so use it and hash only those paths; a journal overflow, a directory
    // event, or a cache that does not cover an existing tracked path falls back to the full walk.
    let scanned = {
        let dirty = if wanted.is_empty() {
            crate::store::watch::DirtyBatch::begin(root)?
        } else {
            None
        };
        let mut from_dirty = None;
        if let Some(batch) = &dirty {
            if !batch.all {
                if let Some(scan) =
                    crate::store::cache::scan_with_dirty(conn, root, &rules, &attrs, &batch.paths)?
                {
                    let have: std::collections::HashSet<&str> =
                        scan.files.iter().map(|f| f.rel.as_str()).collect();
                    let stale = committed.keys().any(|path| {
                        scope.contains(path)
                            && !have.contains(path.as_str())
                            && root.join(path).exists()
                    });
                    if !stale {
                        from_dirty = Some(scan);
                    }
                }
            }
        }
        if let Some(batch) = dirty {
            batch.finish()?;
        }
        match from_dirty {
            Some(scan) => scan,
            None => {
                crate::store::cache::scan_with_cache_paths(conn, root, &rules, &attrs, &wanted)?
            }
        }
    };
    if let Some(first) = scanned.unreadable.first() {
        return Err(bad(format!(
            "cannot read {} ({} more)",
            first,
            scanned.unreadable.len() - 1
        )));
    }
    // Two files on disk can name one repository path only if a name means something different
    // from what the store thinks a separator is. Say which two, rather than letting the insert
    // fail on a primary key and reporting a database constraint to somebody who asked about files.
    {
        let mut seen_rel: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for f in &scanned.files {
            if !seen_rel.insert(f.rel.as_str()) {
                return Err(bad(format!(
                    "two files on disk map to one repository path: {}\na directory name and a file name differ only in the separator byte, and a repository path holds one of them",
                    f.rel
                )));
            }
        }
    }
    for f in scanned.files {
        if !admit(&f.rel) || !in_scope(&f.rel) {
            continue;
        }
        seen.insert(f.rel.clone());
        let old_hash = committed.get(&f.rel).cloned();
        let old_mode = committed_modes
            .get(&f.rel)
            .map(String::as_str)
            .unwrap_or("100644");
        // Windows has no executable bit to read. A checkout there reports 100644 for a file git
        // recorded as 100755; using that report would strip the bit on the next commit. Preserve the
        // committed mode when the platform cannot see it; a real mode change remains a Unix job.
        //
        // A watcher scan returns modes only for the paths it rehashed. A tracked path with no mode
        // answer is unchanged and keeps its committed mode; an untracked one is stat'd here because
        // it is a change the scan did not need to hash (`scan_with_dirty` already included its hash
        // in the known cache).
        let mode: std::borrow::Cow<'static, str> = if !f.mode.is_empty()
            && !(cfg!(windows) && old_hash.is_some() && old_mode != "100644")
        {
            f.mode.clone()
        } else if old_hash.is_some() {
            std::borrow::Cow::Owned(old_mode.to_string())
        } else {
            std::fs::symlink_metadata(root.join(&f.rel))
                .map(|m| crate::store::cache::mode_of_cow(&m))
                .unwrap_or(std::borrow::Cow::Borrowed("100644"))
        };
        let mode_changed = old_mode != mode.as_ref();
        // A staged path is recorded with the bytes of its chosen hunks, not with the hash the walk
        // took from the file, because the file on disk still holds the hunks nobody named.
        let staged_here = staged.get(&f.rel);
        let new_hash = match staged_here {
            Some(s) => s.hash.as_str(),
            None => f.hash.as_str(),
        };
        if old_hash.as_deref() != Some(new_hash) || mode_changed {
            // Only a changed file needs its bytes. A stat cache hit returns an
            // empty body, so read it here rather than opening every file in the
            // tree on every snapshot.
            let content = if let Some(s) = staged_here {
                Some(s.text.clone())
            } else if old_hash.as_deref() == Some(f.hash.as_str()) {
                // Same bytes, different mode. The object is already in the store; there is nothing
                // to write, and reading the file would only turn a metadata change into I/O.
                None
            } else if f.content.is_empty() {
                // Could be a binary file or a cache hit. Read the bytes and
                // classify.
                match crate::store::walk::read_file(&root.join(&f.rel)) {
                    crate::store::walk::ReadOutcome::Text(c) => Some(c),
                    crate::store::walk::ReadOutcome::Binary => {
                        // A symlink's body is its target name, which reading the path cannot
                        // produce - the open follows the link, so a dangling or non-UTF-8 target
                        // fails instead of yielding the name. The name is tiny, so the streaming
                        // path buys nothing there either.
                        let p = root.join(&f.rel);
                        let is_link = std::fs::symlink_metadata(&p)
                            .map(|m| m.file_type().is_symlink())
                            .unwrap_or(false);
                        if is_link {
                            let bytes = crate::store::walk::read_bytes(&p)?;
                            crate::store::put_object_bytes_for(
                                conn,
                                &bytes,
                                Some(f.rel.as_str()),
                                Some(&attrs),
                            )?;
                        } else {
                            let hash = crate::store::hash_file(&p)?;
                            crate::store::put_object_from_file(
                                conn,
                                &p,
                                &hash,
                                std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
                            )?;
                        }
                        // `None`, not `String::new()` (#452, the #343 fix lost in the #379 split).
                        //
                        // The bytes are already in the store from the file itself, so there is no text
                        // to store. Returning `Some("")` here - which is what this arm did after the
                        // split - made the insert call `put_object_for` on an empty string as well,
                        // writing the empty blob `e3b0c442...` and leaving it unreferenced: every
                        // `changeset create` over a repository with a binary file carried one orphan.
                        //
                        // `Some("")` stays a real empty TEXT file elsewhere; the difference is that
                        // this arm never had text in the first place.
                        None
                    }
                    _ => continue,
                }
            } else {
                Some(f.content)
            };
            changes.push((
                f.rel,
                old_hash,
                new_hash.to_string(),
                content,
                mode.into_owned(),
            ));
        }
    }
    let mut tracked: Vec<String> = committed.keys().cloned().collect();
    tracked.sort();
    for path in tracked {
        if !admit(&path) || !in_scope(&path) {
            continue;
        }
        if !seen.contains(&path) && !root.join(&path).exists() {
            deleted.push(path);
        }
    }

    if changes.is_empty() && deleted.is_empty() {
        return Ok(None);
    }

    let id = new_changeset_id(conn, message, author)?;
    let parent = branch_head(conn, &branch)?;

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
         VALUES(?1, ?2, ?3, ?4, 'pending', ?5, ?6)",
        params![id, message, author, now(), parent, branch],
    )?;

    let mut files = Vec::new();
    for (rel, old, new, content, mode) in &changes {
        // A delta against the previous version of this path is what keeps a
        // long editing history small. `old` is that previous version's hash.
        // The path is here and the rules are here, so a text file the rules call large goes out too.
        // Only when there is text. `None` means the bytes came from the file already.
        if let Some(text) = content {
            put_object_for(&tx, text, Some(rel), Some(&attrs), old.as_deref())?;
        }
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash, mode)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![id, rel, old, new, mode],
        )?;
        files.push((rel.clone(), old.clone(), new.clone()));
    }
    for path in &deleted {
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, ?3, NULL)",
            params![id, path, latest_hash(&tx, path, &branch)?],
        )?;
    }
    // The guard that refuses a snapshot the disk has moved past has to know these paths were cut
    // on purpose; without the rows it would refuse to commit every partial stage.
    for path in staged.keys() {
        tx.execute(
            "INSERT OR IGNORE INTO staged_files(changeset, path) VALUES(?1, ?2)",
            params![id, path],
        )?;
    }
    tx.commit()?;

    Ok(Some(NewChangeset { id, files, deleted }))
}

/// Commit one pending changeset. Returns files written; `0` means it was
/// already committed.
pub fn commit_one(conn: &Connection, id: &str) -> ZResult<usize> {
    let tx = conn.unchecked_transaction()?;
    let written = commit_one_in_transaction(&tx, id)?;
    tx.commit()?;
    Ok(written)
}

pub fn commit_one_in_transaction(tx: &rusqlite::Transaction<'_>, id: &str) -> ZResult<usize> {
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT status, COALESCE(branch, 'main') FROM changesets WHERE id = ?1",
            params![id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let (status, branch) = row.ok_or_else(|| {
        crate::support::error::Error::not_found(format!("no such changeset: {}", id))
    })?;
    if status == "committed" {
        return Ok(0);
    }

    let files: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = tx.prepare(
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

    // The caller owns the transaction so creation and publication can roll back together.

    // Re-parent onto the live head so a pending changeset never forks history
    // or orphans an earlier one.
    let head_now = branch_head(tx, &branch)?;
    if head_now.as_deref() != Some(id) {
        tx.execute(
            "UPDATE changesets SET parent = ?1 WHERE id = ?2",
            params![head_now, id],
        )?;
    }

    let mut written = 0usize;
    let mut touched: Vec<(String, String, Option<bool>)> = Vec::new();
    // Prepared once: a changeset that deletes many files asked the same question per file, and
    // re-preparing the statement each time was pure overhead.
    let mut renamed_stmt = tx.prepare(
        "SELECT 1 FROM changeset_files
         WHERE changeset_id = ?1 AND old_hash IS NULL AND new_hash = ?2 AND path <> ?3
         LIMIT 1",
    )?;
    let t_loop = std::time::Instant::now();
    for (path, old, new) in &files {
        match new {
            Some(hash) => {
                // One query answers both questions the loop asks: the current hash (did this path
                // already hold this content) and the next version number. Ordering by the primary
                // key backwards answers it without a sort, and the newest row's hash is the one
                // that belongs with its version; a bare `MAX(version)` column pairing is a SQLite
                // extension and not standard SQL.
                // `hash` stays an Option because the view COALESCEs three tables and a dangling id
                // yields NULL. Deletions write no file_versions row at all.
                let latest: Option<(Option<String>, i64)> = tx
                    .query_row(
                        "SELECT hash, version FROM file_versions WHERE path = ?1 ORDER BY version DESC LIMIT 1",
                        params![path],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let (latest_hash, next_ver) = match latest {
                    Some((h, v)) => (h, v + 1),
                    None => (None, 1),
                };

                if latest_hash.as_deref() != Some(hash.as_str()) {
                    tx.execute(
                        "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
                         VALUES(?1, ?2, ?3, ?4, ?5)",
                        params![path, next_ver, hash, id, now()],
                    )?;
                    written += 1;
                }

                // The committed content is already in `objects`; duplicating it
                // into a working-copy table only doubled the disk for small
                // repositories and nothing ever read it back.
                // `latest` is the answer to "did this path exist before", read before the insert.
                // Asking the store again inside blame would see the row written a few lines up.
                touched.push((path.clone(), hash.clone(), Some(latest_hash.is_some())));
            }
            None => {
                // Deletion: record it as a version with no hash so history can still answer "which
                // changeset removed this file".
                //
                // The blame rows are kept when this changeset also added the same content under
                // another path, because that is a rename: the file still exists, under a new name,
                // and the lines keep the authors they had. Deleting them here was why `blame` after
                // a rename attributed every surviving line to the commit that moved the file - the
                // rows it would have inherited from were gone by the time anyone asked.
                //
                // A real deletion drops them, so `blame_ranges` does not grow a permanent row set
                // for every path that ever existed.
                let found: Option<i64> = renamed_stmt
                    .query_row(params![id, old, path], |r| r.get(0))
                    .optional()?;
                let renamed = found.is_some();
                if !renamed {
                    tx.execute("DELETE FROM blame_ranges WHERE path = ?1", params![path])?;
                }
                written += 1;
            }
        }
    }

    // The statement borrows the transaction; release it before the commit consumes it.
    drop(renamed_stmt);

    // Record how far this changeset is from a root. A commit is one more than its highest parent,
    // which is the number git calls `generation` and every history walk in git, Jujutsu, Sapling and
    // Wren uses to skip a level. Written at commit time so it is never derived on a read.
    let generation: i64 = {
        let p1: Option<String> = tx
            .query_row(
                "SELECT parent FROM changesets WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let p2: Option<String> = tx
            .query_row(
                "SELECT parent2 FROM changesets WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let gen_of = |p: &Option<String>| -> i64 {
            p.as_ref()
                .and_then(|h| {
                    tx.query_row(
                        "SELECT COALESCE(generation, 0) FROM changesets WHERE id = ?1",
                        params![h],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok()
                })
                .unwrap_or(0)
        };
        1 + gen_of(&p1).max(gen_of(&p2))
    };
    tx.execute(
        "UPDATE changesets SET status = 'committed', generation = ?2 WHERE id = ?1",
        params![id, generation],
    )?;
    crate::store::set_branch_head(tx, &branch, id)?;

    // Advance the recorded checkout when this commit was made on top of exactly the tree the disk
    // describes, and only then.
    //
    // A commit does not rewrite files, so the disk already holds the new head - but only if the new
    // head is the parent's tree plus what the user just committed. If the parent is not the recorded
    // checkout, the head may carry paths this disk never held (a push, a restore), and claiming the
    // disk describes it would call them deleted again, which is the bug (#342). A merge is excluded
    // for the same reason: it brings in a whole side's paths.
    //
    // O(1): one state read and one null check, not a tree walk. Commit cost is measured in
    // milliseconds and a tree walk here would scale with repository size.
    let parent_is_checkout = {
        let recorded = crate::store::get_state(tx, &format!("checkout_head:{branch}"))?;
        let parent: Option<String> = tx
            .query_row(
                "SELECT parent, parent2 FROM changesets WHERE id = ?1",
                params![id],
                |r| {
                    let p: Option<String> = r.get(0)?;
                    let p2: Option<String> = r.get(1)?;
                    Ok((p, p2))
                },
            )
            .map(|(p, p2)| if p2.is_none() { p } else { None })
            .unwrap_or(None);
        match (recorded.as_deref(), parent.as_deref()) {
            // The first commit in a branch, with no record yet: the tree it just wrote IS what the disk
            // holds, because the commit was built from this disk. Without this arm a new repository
            // never got its first record, and every later `status` fell back to calling a path the
            // branch has and the disk never had `D` - the bug #342 fixed and #453 reopened.
            (None, None) => true,
            (Some(r), Some(p)) => !r.is_empty() && r == p,
            // A record that says "" means a checkout that materialised nothing (an older repository, or
            // a `restore` that wrote the tree from history). It is not evidence either way, so it is
            // not advanced here.
            _ => false,
        }
    };
    if parent_is_checkout {
        crate::store::set_state(tx, &format!("checkout_head:{branch}"), id)?;
    }

    let t_blame = std::time::Instant::now();
    recompute_blame(tx, &touched)?;
    let blame_ms = t_blame.elapsed().as_secs_f64() * 1000.0;
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "commit: {} file(s) loop {:.1}ms blame {:.1}ms",
            files.len(),
            t_loop.elapsed().as_secs_f64() * 1000.0 - blame_ms,
            blame_ms
        );
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SHA-256 of the empty string: the blob a binary snapshot used to store by accident.
    const EMPTY_BLOB: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("gesta-create-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        d
    }

    #[test]
    fn a_named_path_that_climbs_out_of_the_repository_is_refused() {
        // A named path goes into `Path::join` and a prefix comparison. `..` climbs out through both,
        // and before this it was accepted and then matched nothing: `--path ../evil.txt` answered
        // "nothing to snapshot: working tree matches branch main", a silent no-op where the caller
        // asked for something the tool cannot do.
        let d = scratch("climb");
        std::fs::write(d.join("a.txt"), b"a\n").unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        let err = match create_changeset_scoped(
            &conn,
            &d,
            "escape",
            "t",
            &["../evil.txt".to_string()],
            &[],
        ) {
            Ok(_) => panic!("a climbing path was accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("not a repository-relative path") && err.contains("evil.txt"),
            "the refusal must name the path: {err}"
        );

        // A path inside the repository still works, so the guard is not refusing every named path.
        let cs = create_changeset_scoped(&conn, &d, "ok", "t", &["a.txt".to_string()], &[])
            .unwrap()
            .expect("a path inside the repository must snapshot");
        assert_eq!(cs.files.len(), 1);
    }

    #[test]
    fn a_snapshot_with_a_binary_file_stores_no_unreferenced_empty_blob() {
        // #452, which is #343 coming back. The #343 fix made the text field an `Option<String>` so the
        // binary arm could say "the bytes are already in the store"; the #379 file split moved
        // `create_changeset` into this file and collapsed it back to `String`, with the binary arm
        // answering `String::new()`. The insert then called `put_object_for` on that empty string,
        // writing the empty blob and leaving it unreferenced.
        //
        // Measured through the CLI before the fix: `changeset create` over one text file and one
        // binary file gave `repository is consistent (3 object(s), 1 orphan(s))`, and the orphan was
        // `e3b0c442...`.
        //
        // Both files are present on purpose. With only the binary file the empty blob is never
        // written, which is why a test built that way would pass on the broken code - the arm that
        // stores text has to run for the bug to appear.
        let d = scratch("bin");
        std::fs::write(d.join("t.txt"), b"text\n").unwrap();
        std::fs::write(d.join("bin.dat"), [0u8, 1, 2, 255, 254, 0, 7]).unwrap();

        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        let cs = create_changeset(&conn, &d, "mixed", "t").unwrap().unwrap();
        commit_one(&conn, &cs.id).unwrap();

        let stored: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
                rusqlite::params![EMPTY_BLOB],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stored, 0,
            "a binary snapshot must not store the empty blob; it was never text"
        );

        let orphans: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM objects o WHERE NOT EXISTS (
                    SELECT 1 FROM changeset_files cf
                     WHERE cf.new_hash = o.hash OR cf.old_hash = o.hash
                 ) AND NOT EXISTS (
                    SELECT 1 FROM file_versions fv WHERE fv.hash = o.hash
                 )",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0, "and nothing else is left unreferenced");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_really_empty_text_file_still_stores_its_blob() {
        // The other half of #343, and the reason the fix is `Option<String>` rather than "skip
        // zero-length content": `Some("")` is a real empty text file, its object is the empty blob,
        // and `new_hash` names it. Skipping it would make the file vanish from the history.
        let d = scratch("empty");
        std::fs::write(d.join("empty.txt"), b"").unwrap();

        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        let cs = create_changeset(&conn, &d, "empty", "t").unwrap().unwrap();
        commit_one(&conn, &cs.id).unwrap();

        let (stored, referenced): (i64, i64) = conn
            .query_row(
                "SELECT
                   (SELECT COUNT(*) FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1),
                   (SELECT COUNT(*) FROM changeset_files WHERE new_hash = ?1)",
                rusqlite::params![EMPTY_BLOB],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, 1, "the empty file's object has to exist");
        assert_eq!(referenced, 1, "and the changeset has to name it");

        let _ = std::fs::remove_dir_all(&d);
    }

    fn scratch_453(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("gesta-firstrec-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        d
    }

    fn fresh_453(tag: &str) -> (std::path::PathBuf, rusqlite::Connection) {
        let d = scratch_453(tag);
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        (d, conn)
    }

    #[test]
    fn the_first_commit_records_what_the_disk_holds() {
        // #453, reopening #342. `commit_one` advanced `checkout_head:<branch>` only when the commit's
        // parent matched the EXISTING record. A new repository has no record, so the first commit never
        // wrote one and nothing else in the commit path did either - `restore_worktree` normally does,
        // and a commit does not call it.
        //
        // With no record, `wt_delta` cannot tell "this disk never had the file" from "the user deleted
        // it", and falls back to `D`. Measured through the CLI: with the arm removed, a branch carrying
        // a path this disk never held printed `deleted (1): D them.txt`; with it, `not checked out`.
        let (d, conn) = fresh_453("main");
        std::fs::write(d.join("a.txt"), b"a\n").unwrap();

        let cs = create_changeset(&conn, &d, "first", "t").unwrap().unwrap();
        commit_one(&conn, &cs.id).unwrap();

        assert_eq!(
            crate::store::get_state(&conn, "checkout_head:main")
                .unwrap()
                .as_deref(),
            Some(cs.id.as_str()),
            "the first commit has to record the tree it just wrote, or every later status is blind"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_record_of_nothing_is_never_advanced() {
        // The other side of the same arm: (None, Some(parent)) and (Some(""), Some(parent)) are not
        // evidence that the disk holds the commit, so the record must not move. Advancing it there
        // would hide a real difference between the branch and the disk behind a record that claims
        // they agree.
        let (d, conn) = fresh_453("second");
        std::fs::write(d.join("a.txt"), b"a\n").unwrap();
        let first = create_changeset(&conn, &d, "first", "t").unwrap().unwrap();
        commit_one(&conn, &first.id).unwrap();
        crate::store::set_state(&conn, "checkout_head:main", "").unwrap();

        std::fs::write(d.join("b.txt"), b"b\n").unwrap();
        let second = create_changeset(&conn, &d, "second", "t").unwrap().unwrap();
        commit_one(&conn, &second.id).unwrap();

        assert_eq!(
            crate::store::get_state(&conn, "checkout_head:main")
                .unwrap()
                .as_deref(),
            Some(""),
            "a record of empty is not evidence either way and must not be advanced"
        );

        let _ = std::fs::remove_dir_all(&d);
    }
}
