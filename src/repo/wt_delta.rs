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

    // The committed tree is fetched once. Asking per file made this quadratic:
    // each lookup re-walked the whole parent chain.
    let t_ms0 = std::time::Instant::now();
    let committed = committed_tree(conn, branch)?;
    let ms_committed = t_ms0.elapsed().as_millis();

    // The tree the disk was last written from, which is how a missing file is told apart from one
    // that never arrived (#342). `None` when no checkout has been recorded - an older repository -
    // and then a missing path is called deleted, as before: that is the safe answer for a user who
    // did remove the file, and it is the only one available.
    // The scan uses the stat cache, so an unchanged file is not re-read from
    // disk and re-hashed on every `status`.
    let attrs = crate::support::attributes::Rules::load(root);
    let t_scan0 = std::time::Instant::now();
    let scanned = crate::store::cache::scan_with_cache(conn, root, &rules, &attrs)?;
    let ms_scan = t_scan0.elapsed().as_millis();
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] committed_tree {} ms, scan_with_cache {} ms",
            ms_committed, ms_scan
        );
    }
    d.skipped_dirs = scanned.skipped_dirs.clone();
    let t_cmp0 = std::time::Instant::now();
    for f in &scanned.files {
        // A sparse checkout leaves out-of-scope files on disk. Counting them
        // would report the rest of the repository as new.
        if !scope.contains(&f.rel) {
            continue;
        }
        seen.insert(f.rel.as_str());
        match committed.get(&f.rel) {
            None => d.added.push(f.rel.clone()),
            Some(old) if old != &f.hash => d.modified.push(f.rel.clone()),
            Some(_) => d.unchanged += 1,
        }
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

    // Which tracked paths the scan did not find. Normally none, and then the checked-out tree is
    // never read at all: loading it is `tree_at`, which walks the ancestry and materialises 86,453
    // rows - measured at 168 ms of a 540 ms `status` on the kernel tree - and it exists only to
    // tell a deletion from a path that arrived by a push. A clean tree has no such question.
    let missing: Vec<&String> = committed
        .keys()
        .filter(|path| scope.contains(path))
        .filter(|path| !crate::repo::subrepo::is_inside_sub(path, &subs))
        .filter(|path| !seen.contains(path.as_str()))
        .collect();

    if !missing.is_empty() {
        // The tree the disk was last written from, which is how a missing file is told apart from
        // one that never arrived (#342). `None` when no checkout has been recorded - an older
        // repository - and then a missing path is called deleted, as before: that is the safe
        // answer for a user who did remove the file, and it is the only one available.
        let t_co0 = std::time::Instant::now();
        let checked_out_tree: Option<Vec<(String, String)>> =
            match crate::store::get_state(conn, &format!("checkout_head:{branch}"))? {
                Some(head) if !head.is_empty() => Some(crate::store::tree_at(conn, &head)?),
                _ => None,
            };
        let checked_out_set: Option<std::collections::HashSet<&str>> = checked_out_tree
            .as_ref()
            .map(|tree| tree.iter().map(|(p, _)| p.as_str()).collect());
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
                Some(set) if !set.contains(path.as_str()) => d.absent.push(path.clone()),
                _ => d.deleted.push(path.clone()),
            }
        }
    }

    Ok(d)
}
