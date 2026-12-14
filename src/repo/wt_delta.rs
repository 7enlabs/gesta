//! The working-tree diff: what differs from the head, and what a commit would carry.
//!
//! Split out of `repo/mod.rs` (#379). Not to be confused with `repo::worktree`, which is linked
//! worktrees. This module is the diff of the tree that is checked out: the one part of the repo tier
//! that reads the filesystem rather than the object store.

use super::*;

/// What a diff of the working tree against a branch found.
pub struct WorktreeDelta {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    /// Gone from the disk after having been checked out here. The user removed them (#342).
    pub deleted: Vec<String>,
    /// In the branch, never on this disk. A push put them there, or a restore replaced the history
    /// underneath a tree that never had them. Reporting these as `deleted` told the user they had
    /// removed files they never saw, and acting on it recorded a deletion of content they wanted.
    pub absent: Vec<String>,
    pub unchanged: usize,
    /// Files served from the stat cache, and files that had to be re-hashed.
    pub cached: usize,
    pub rehashed: usize,
    /// Convention directories the scan stepped over (`build/`, `target/`, `node_modules/`, ...).
    /// Carried so `status` can name them: a tree reported clean while a populated `build/` sits on
    /// disk is accurate about the walk and misleading about the tree.
    pub skipped_dirs: Vec<String>,
}

/// Refuse a tree rewrite that would destroy uncommitted work (#270).
///
/// A merge, a fast-forward and a bisect checkout all end by writing the committed tree over the
/// working tree. `restore_worktree` writes every tracked file unconditionally and deletes tracked
/// files the new tree no longer names, so an edit that was never committed disappears with no
/// error, no stash and no warning.
///
/// `paths` is what the move is about to touch. Only those paths are checked: refusing because some
/// unrelated file is dirty would make merges unusable in a tree with work in progress, which is the
/// normal state of a tree. The rule the stash code already states is the rule here - a move must
/// refuse rather than destroy.
///
/// A file that is dirty and *not* touched by the move is left alone deliberately: the write never
/// reaches it, and `restore_worktree` only rewrites paths named by the new tree.
pub fn refuse_if_dirty(
    conn: &Connection,
    root: &Path,
    branch: &str,
    paths: &[String],
) -> ZResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    // Compare the disk against the branch that is CHECKED OUT, not against `branch`.
    //
    // `branch` is the merge target, and the two are usually different: `gesta branch merge feature
    // --target main` runs from a tree sitting on `feature`. Diffing against `main` there reported
    // every file `feature` changed as an uncommitted edit, so the merge refused in the ordinary
    // case - `bench/conflicts.py` measures exactly that shape and went red. "Uncommitted" means
    // "differs from the checked out head"; it says nothing about the branch being merged into.
    let checkout = crate::store::current_branch(conn)?;
    let d = diff_worktree(conn, root, &checkout)?;
    let touched: std::collections::HashSet<&str> = paths.iter().map(|p| p.as_str()).collect();
    let mut clashes: Vec<&str> = Vec::new();
    for p in d
        .modified
        .iter()
        .chain(d.added.iter())
        .chain(d.deleted.iter())
    {
        if touched.contains(p.as_str()) {
            clashes.push(p.as_str());
        }
    }
    if clashes.is_empty() {
        return Ok(());
    }
    clashes.sort_unstable();
    clashes.dedup();
    Err(bad(format!(
        "refusing to move {:?}: the working tree has uncommitted changes to {} file(s) this move \
         would overwrite - {}. Commit them, or stash them first: this command writes the committed \
         tree over the working tree, so proceeding would discard the edits without a way back.",
        branch,
        clashes.len(),
        clashes.join(", ")
    )))
}

/// Compare the working tree to `branch`.
pub fn diff_worktree(conn: &Connection, root: &Path, branch: &str) -> ZResult<WorktreeDelta> {
    let rules = load_ignore_rules(root, conn)?;
    let scope = crate::store::sparse::SparseScope::load(conn)?;
    let mut d = WorktreeDelta {
        added: Vec::new(),
        modified: Vec::new(),
        deleted: Vec::new(),
        absent: Vec::new(),
        unchanged: 0,
        cached: 0,
        rehashed: 0,
        skipped_dirs: Vec::new(),
    };
    // Paths seen on disk, borrowed from the scan result. Cloning each one was 100,000 allocations
    // for a set that is read once, right here.
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();

    // The committed tree is fetched once, sorted by path for merge-join comparison. It is independent
    // of the worktree scan, and at 100,000 files each is 30-100 ms, so read it on a second connection
    // while the scan walks this one. The join is the slower phase, not their sum.
    let branch_owned = branch.to_string();
    let tree_loader = conn
        .path()
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty() && p != std::path::Path::new(":memory:"))
        .map(|db| {
            std::thread::spawn(move || -> Result<crate::repo::diff::TreeView, String> {
                let c = rusqlite::Connection::open(&db).map_err(|e| e.to_string())?;
                committed_tree_view(&c, &branch_owned).map_err(|e| e.to_string())
            })
        });
    let t_ms0 = std::time::Instant::now();

    // The tree the disk was last written from, which is how a missing file is told apart from one
    // that never arrived (#342). `None` when no checkout has been recorded - an older repository -
    // and then a missing path is called deleted, as before: that is the safe answer for a user who
    // did remove the file, and it is the only one available.
    // The scan uses the stat cache, so an unchanged file is not re-read from
    // disk and re-hashed on every `status`.
    let attrs = crate::support::attributes::Rules::load(root);
    let t_scan0 = std::time::Instant::now();
    // When a watcher is running, the journal says which paths changed and the cache answers the
    // rest. A directory event or an overflow says the journal cannot answer, and the full scan runs.
    let dirty = crate::store::watch::DirtyBatch::begin(root)?;
    let mut scanned = match &dirty {
        Some(batch) if !batch.all => {
            match crate::store::cache::scan_with_dirty(conn, root, &rules, &attrs, &batch.paths)? {
                Some(scan) => scan,
                None => {
                    crate::store::cache::scan_with_cache_opts(conn, root, &rules, &attrs, false)?
                }
            }
        }
        _ => crate::store::cache::scan_with_cache_opts(conn, root, &rules, &attrs, false)?,
    };
    if let Some(batch) = dirty {
        batch.finish()?;
    }
    let committed = match tree_loader {
        Some(handle) => match handle.join() {
            Ok(Ok(tree)) => tree,
            _ => committed_tree_view(conn, branch)?,
        },
        None => committed_tree_view(conn, branch)?,
    };
    // A branch may track a path inside a convention directory. The default walk skips that directory,
    // so the path would land in `missing` and be reported as deleted even though it is on disk
    // (#712). If the committed tree names any path under a skipped directory, redo the scan with those
    // directories explicitly opened; the second walk is paid only by repositories that track one.
    if !scanned.skipped_dirs.is_empty() {
        // One pass over the committed tree, not one pass per skipped directory.
        //
        // This was `skipped_dirs.iter().filter(|dir| committed.iter().any(...))`: for each directory
        // the walk skipped, scan all 97,399 committed paths. On the Linux import that is the whole
        // `committed_tree join` phase, measured at **682 ms** of a 925 ms `status` - and it also
        // decided `tracked_dirs` was non-empty, which forced a second full walk (`scan_with_cache`
        // 682 ms, `walk 242 ms`).
        //
        // Recorded as a skip instead: which directories the committed tree names under can be read
        // off the paths themselves. A directory is tracked when some path equals it or continues with
        // `dir/`, so every path prefix of every path is a candidate, and the tree is walked once.
        let mut tracked_set: std::collections::HashSet<&str> = std::collections::HashSet::new();
        // Indexed rather than iterated: the packed tree hands out borrowed paths, and iterating it
        // would mean building a pair of `String`s per entry just to throw them away here.
        for i in 0..committed.len() {
            let path = committed.path(i);
            // The path itself, because the old predicate was `path == dir || path.starts_with("dir/")`
            // and a committed path that IS the directory name has to keep matching.
            tracked_set.insert(path);
            let mut idx = path.len();
            while let Some(pos) = path[..idx].rfind('/') {
                tracked_set.insert(&path[..pos]);
                idx = pos;
            }
        }
        let tracked_dirs: Vec<String> = scanned
            .skipped_dirs
            .iter()
            .filter(|dir| tracked_set.contains(dir.as_str()))
            .cloned()
            .collect();
        if !tracked_dirs.is_empty() {
            scanned = crate::store::cache::scan_with_cache_paths(
                conn,
                root,
                &rules,
                &attrs,
                &tracked_dirs,
            )?;
        }
    }
    let ms_committed = t_ms0.elapsed().as_millis();
    let ms_scan = t_scan0.elapsed().as_millis();
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] committed_tree join {} ms, scan_with_cache {} ms",
            ms_committed, ms_scan
        );
    }
    d.skipped_dirs = scanned.skipped_dirs.clone();
    let t_cmp0 = std::time::Instant::now();

    // Merge-join: both scanned.files and committed are sorted by path.
    // Collect missing committed paths for later deleted/absent classification.
    let mut ci = 0;
    let mut missing: Vec<String> = Vec::new();
    for f in &scanned.files {
        if !scope.contains(&f.rel) {
            continue;
        }
        seen.insert(f.rel.as_str());
        // Advance committed iterator to catch up to f.rel
        while ci < committed.len() && committed.path(ci) < f.rel.as_str() {
            // Committed path not on disk - collect for classification
            missing.push(committed.path(ci).to_string());
            ci += 1;
        }
        if ci < committed.len() && committed.path(ci) == f.rel.as_str() {
            // Path exists in both
            if committed.hash(ci) != f.hash {
                d.modified.push(f.rel.clone());
            } else {
                d.unchanged += 1;
            }
            ci += 1;
        } else {
            // Path on disk but not in committed -> added
            d.added.push(f.rel.clone());
        }
    }
    // Remaining committed paths are missing from disk
    while ci < committed.len() {
        missing.push(committed.path(ci).to_string());
        ci += 1;
    }

    let ms_compare = t_cmp0.elapsed().as_millis();
    if let Some(first) = scanned.unreadable.first() {
        // A file that cannot be read cannot be compared, so reporting it as
        // unchanged or missing would be a lie either way.
        return Err(bad(format!(
            "cannot read {} ({} more)",
            first,
            scanned.unreadable.len() - 1
        )));
    }
    d.cached = scanned.cached;
    d.rehashed = scanned.rehashed;

    // Files tracked on the branch but absent from disk. A path outside the sparse scope was never
    // supposed to be on disk, so its absence is not a deletion: reporting it as one would let a
    // commit wipe the whole repo.
    //
    // The scan already stat-ed every path on disk, so a committed path is missing exactly when the
    // scan did not report it. The older loop asked the filesystem again for every tracked path,
    // which was a second stat per file, and it cloned and sorted all 100,000 keys to do it.
    // A subrepository whose checkout is missing is not a deletion either: reporting it as one would
    // let a single commit remove the pointer to the child.
    // Submodule checkouts are excluded for the same reason a subrepository checkout is:
    // their files belong to another repository.
    let mut subs = crate::repo::subrepo::excluded_paths(conn);
    subs.extend(crate::repo::submodule::excluded_paths(root));

    // Classify missing committed paths: deleted if in checked-out tree, absent otherwise.
    let missing: Vec<String> = missing
        .into_iter()
        .filter(|path| scope.contains(path))
        .filter(|path| !crate::repo::subrepo::is_inside_sub(path, &subs))
        .collect();

    if !missing.is_empty() {
        // The tree the disk was last written from, which is how a missing file is told apart from
        // one that never arrived (#342). `None` when no checkout has been recorded - an older
        // repository - and then a missing path is called deleted, as before: that is the safe
        // answer for a user who did remove the file, and it is the only one available.
        let t_co0 = std::time::Instant::now();
        // Only the missing paths are asked about, not the whole tree.
        //
        // This was `tree_at(conn, &head)` - build all 97,399 rows to answer a question about the three
        // that are missing. Measured on the Linux import: 187 ms of a 995 ms `status`, and the answer
        // is one set membership per missing path. `paths_in_tree` asks the same tree for those paths by
        // primary key: 0.8 ms on the same store.
        let missing_paths: Vec<String> = missing.iter().map(|p| (*p).to_string()).collect();
        let checked_out_set: Option<std::collections::HashSet<String>> =
            match crate::store::get_state(conn, &format!("checkout_head:{branch}"))? {
                Some(head) if !head.is_empty() => {
                    Some(crate::store::paths_in_tree(conn, &head, &missing_paths)?)
                }
                _ => None,
            };
        if std::env::var_os("GESTA_PROFILE").is_some() {
            eprintln!(
                "[p] compare {} ms, checked_out_tree {} ms for {} missing of {}",
                ms_compare,
                t_co0.elapsed().as_millis(),
                missing.len(),
                committed.len()
            );
        }
        for path in missing {
            // Which of the two this is depends on whether the path was ever checked out here.
            //
            // A file the user deleted was on disk, so the tree this working copy was materialised
            // from named it. A file that arrived by a push was never on disk: that tree did not name
            // it. With no recorded tree there is nothing to compare against, so the old answer stands.
            match &checked_out_set {
                Some(set) if !set.contains(path.as_str()) => d.absent.push(path),
                _ => d.deleted.push(path),
            }
        }
    }

    Ok(d)
}
