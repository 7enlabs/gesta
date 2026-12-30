//! Applying a merge or a cherry-pick: the preview, the three-way apply, and the conflict copies.
//!
//! Split out of `repo/mod.rs` (#379). The text-level three-way merge itself lives in
//! `repo/merge.rs` and knows nothing about changesets; this module is the layer that turns a
//! changeset graph into calls to it, and that is the part worth reading on its own when a merge
//! does something surprising.
//!
//! `write_conflict_copy` is here rather than with the merge algorithm because it writes to the
//! working tree, and a failed merge is the only caller.

use super::*;
use std::collections::HashMap;

/// Append a conflict copy of a file so a failed merge never loses the other side.
pub fn write_conflict_copy(root: &Path, path: &str, theirs: &str) -> ZResult<String> {
    write_conflict_copy_bytes(root, path, theirs.as_bytes())
}

fn write_conflict_copy_bytes(root: &Path, path: &str, theirs: &[u8]) -> ZResult<String> {
    // Through the shared writer: a conflict copy is still a path from the tree, and
    // `<path>.theirs` could climb out with `..` or point at a symlink (#427).
    super::diff::write_worktree_file(root, &format!("{}.theirs", path), None, theirs)?;
    Ok(format!("{}.theirs", path))
}

/// Check every filesystem shape before a merge writes, commits, or moves a head.
///
/// `restore_worktree` can fail when a tree changes `dir` from a file to `dir/file` (or the
/// reverse). Running that after the branch transaction leaves history ahead of disk. A merge also
/// writes conflict copies, so this check must happen before those copies are materialised.
fn refuse_if_path_shape_conflicts(
    root: &Path,
    writes: &[String],
    removals: &[String],
) -> ZResult<()> {
    for path in writes {
        let target = super::diff::target_inside(root, path)?;
        let mut parent = target.parent();
        while let Some(dir) = parent {
            match fs::symlink_metadata(dir) {
                Ok(meta) if !meta.file_type().is_dir() => {
                    return Err(bad(format!(
                        "refusing merge: {} needs directory {}, but working tree has a file there",
                        path,
                        dir.strip_prefix(root).unwrap_or(dir).display()
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if dir == root {
                break;
            }
            parent = dir.parent();
        }
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_dir() {
                return Err(bad(format!(
                    "refusing merge: {} is a directory, but incoming tree needs a file",
                    path
                )));
            }
        }
    }
    for path in removals {
        let target = super::diff::target_inside(root, path)?;
        if fs::symlink_metadata(&target)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false)
        {
            return Err(bad(format!(
                "refusing merge: {} is a directory, but incoming tree removes a file",
                path
            )));
        }
    }
    Ok(())
}

/// Result of a merge attempt.
#[derive(Debug)]
pub struct MergeOutcome {
    pub applied: Vec<String>,
    pub conflicts: Vec<String>,
    /// One structured report per conflicted file, with both sides and line
    /// numbers, so a caller can hand it to an agent instead of markers.
    pub reports: Vec<crate::repo::conflict::ConflictReport>,
    pub merge_changeset: Option<String>,
}

/// Compute what merging `source` into `target` would conflict on, without
/// touching the working tree, the branch heads, or the database.
///
/// A merge that stops on conflict has already written markers to disk, which is
/// fine for a person but wasteful for an agent: it would have to read files it
/// is about to overwrite. This answers the same question from the object store.
pub fn merge_preview(
    conn: &Connection,
    _root: &Path,
    source: &str,
    target: &str,
) -> ZResult<Vec<crate::repo::conflict::ConflictReport>> {
    let src_head = branch_head(conn, source)?;
    let tgt_head = branch_head(conn, target)?;
    let Some(src_head) = src_head else {
        return Ok(Vec::new());
    };
    if Some(src_head.clone()) == tgt_head {
        return Ok(Vec::new());
    }

    let tgt_head_for_bases = tgt_head.clone().unwrap_or_default();
    let bases = merge_bases(conn, &tgt_head_for_bases, &src_head)?;
    let base: Option<String> = if bases.is_empty() {
        None
    } else if bases.len() == 1 {
        Some(bases[0].clone())
    } else {
        // Multiple merge bases: pick the first one, matching what merge_branch does.
        // A true recursive merge of the base trees would be more accurate but is
        // significantly more complex. Using the first base matches merge_branch's
        // behavior and is a documented limitation.
        Some(bases[0].clone())
    };

    let src_anc = crate::store::ancestors(conn, &src_head)?;
    let tgt_anc: Vec<String> = match &tgt_head {
        Some(t) => crate::store::ancestors(conn, t)?,
        None => Vec::new(),
    };
    let base_set: std::collections::HashSet<String> = match &base {
        Some(b) => crate::store::ancestors(conn, b)?.into_iter().collect(),
        None => std::collections::HashSet::new(),
    };

    let collect = |ids: &[String],
                   exclude: &std::collections::HashSet<String>|
     -> ZResult<Vec<String>> {
        let mut out = std::collections::HashSet::new();
        let mut stmt = conn.prepare("SELECT path FROM changeset_files WHERE changeset_id = ?1")?;
        for id in ids {
            if exclude.contains(id) {
                continue;
            }
            let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
            for r in rows {
                out.insert(r?);
            }
        }
        Ok(out.into_iter().collect())
    };

    let mut all: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in collect(&src_anc, &base_set)? {
        all.insert(p);
    }
    for p in collect(&tgt_anc, &base_set)? {
        all.insert(p);
    }
    let mut paths: Vec<String> = all.into_iter().collect();
    paths.sort();

    let read = |path: &str, rev: Option<&String>| -> ZResult<String> {
        match rev {
            Some(r) => match hash_at_point(conn, path, r)? {
                Some(h) => get_object(conn, &h),
                None => Ok(String::new()),
            },
            None => Ok(String::new()),
        }
    };

    let mut reports = Vec::new();
    for path in &paths {
        let base_text = read(path, base.as_ref())?;
        let our_text = read(path, tgt_head.as_ref())?;
        let their_text = read(path, Some(&src_head))?;
        if let Some(rep) = crate::repo::conflict::report(path, &base_text, &our_text, &their_text) {
            reports.push(rep);
        }
    }
    Ok(reports)
}

/// Merge `source` into `target` with a real three-way merge.
///
/// Writes merged content to disk, records a merge changeset with two parents,
/// and refuses to move the target head when any file conflicts.
/// Land the side's whole tree on the target as ONE changeset with a single parent.
///
/// This is `git merge --squash` plus the commit: the target gains the side's content, and the side's
/// individual changesets never appear in the target's history. The tree is not computed by a
/// three-way merge over paths - a squash has no "ours vs theirs" to resolve against a base, it takes
/// the side's tree as the answer - so a path the side deleted is deleted here, and one it added is
/// added. That is why a squash cannot conflict: whatever the side ended as, that is what lands.
///
/// The parent is the target head alone. Recording the side as a second parent would make it a merge,
/// and then the side's changesets WOULD be in the target's history, which is what squash exists to
/// avoid.
fn squash_into(
    conn: &Connection,
    root: &Path,
    source: &str,
    target: &str,
    src_head: &str,
    tgt_head: &Option<String>,
    author: &str,
) -> ZResult<MergeOutcome> {
    // The side's CHANGES relative to the merge base, applied to the target's tree.
    //
    // Taking the side's tree verbatim is the first version of this and it is wrong: the target's own
    // files are not in the side's history, so a squash-merge of `feat` into `main` deleted every file
    // that only `main` had. `git merge --squash` produces the merged tree, not the side's tree.
    let base_id = match tgt_head {
        Some(t) => merge_base(conn, t, src_head)?,
        None => None,
    };
    let base_tree: HashMap<String, String> = match &base_id {
        Some(b) => crate::store::tree_at(conn, b)?.into_iter().collect(),
        None => HashMap::new(),
    };
    let side_tree: Vec<(String, String)> = crate::store::tree_at(conn, src_head)?;
    let mut result: HashMap<String, String> = match tgt_head {
        Some(t) => crate::store::tree_at(conn, t)?.into_iter().collect(),
        None => HashMap::new(),
    };

    let mut side: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (path, hash) in &side_tree {
        side.insert(path.clone());
        // Changed on the side, relative to where the two branches parted. Unchanged paths keep
        // whatever the target already had, which may be newer than the base.
        if base_tree.get(path) != Some(hash) {
            result.insert(path.clone(), hash.clone());
        }
    }
    for path in base_tree.keys() {
        // Dropped on the side: dropped here too. A path the target created after the split and the
        // side never saw is NOT in `base_tree`, so it survives - which is what a merge does.
        if !side.contains(path) {
            result.remove(path);
        }
    }

    // What the squash actually changes, relative to the target's tree: the rows to write and the
    // dirty check's list.
    let target_tree: HashMap<String, String> = match tgt_head {
        Some(t) => crate::store::tree_at(conn, t)?.into_iter().collect(),
        None => HashMap::new(),
    };
    let mut added_or_changed: Vec<(String, String)> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    for (path, hash) in &result {
        if target_tree.get(path) != Some(hash) {
            added_or_changed.push((path.clone(), hash.clone()));
        }
    }
    for path in target_tree.keys() {
        if !result.contains_key(path) {
            removed.push(path.clone());
        }
    }
    added_or_changed.sort();
    removed.sort();

    let mut touched: Vec<String> = added_or_changed.iter().map(|(p, _)| p.clone()).collect();
    touched.extend(removed.iter().cloned());
    touched.sort();
    // Before anything is written (#270, #429).
    refuse_if_dirty(conn, root, target, &touched)?;

    let message = format!("squash {} into {}", source, target);
    let id = new_changeset_id(conn, &message, author)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch)
         VALUES(?1, ?2, ?3, ?4, 'committed', ?5, NULL, ?6)",
        params![id, message, author, now(), tgt_head, target],
    )?;
    for (path, hash) in &added_or_changed {
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, ?3, ?4)",
            params![id, path, target_tree.get(path), hash],
        )?;
        let next_ver: i64 = tx.query_row(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM file_versions WHERE path = ?1",
            params![path],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![path, next_ver, hash, id, now()],
        )?;
    }
    for path in &removed {
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, ?3, NULL)",
            params![id, path, target_tree.get(path)],
        )?;
    }
    crate::store::set_branch_head(&tx, target, &id)?;
    tx.commit()?;

    // The working tree has to describe the squashed tree. `restore_worktree` writes the target's whole
    // tree, which is the simplest thing that cannot be half-right.
    crate::repo::restore_worktree(conn, root, target)?;

    let mut applied: Vec<String> = added_or_changed.into_iter().map(|(p, _)| p).collect();
    applied.sort();
    Ok(MergeOutcome {
        applied,
        conflicts: Vec::new(),
        reports: Vec::new(),
        merge_changeset: Some(id),
    })
}

/// How a merge should land.
///
/// git offers `--no-ff`, `--ff-only`, `--squash` and (via separate commands) rebase and no-commit.
/// The names here are the ones an operator types, and each has one behaviour that a test pins:
///
///   `merge`    - the existing behaviour: fast-forward when possible, otherwise one merge changeset
///                with two parents.
///   `no-ff`    - always a merge changeset, even when the target is behind. Release branches use
///                this to keep the shape of history reviewable.
///   `ff-only`  - only when the target is an ancestor of the source. Otherwise refuse: a merge
///                changeset that nobody asked for is worse than a refusal, and a CI job that expects
///                a linear history can then fail loudly instead of quietly gaining a merge.
///   `squash`   - one changeset on the target holding the whole side's tree, with a single parent.
///                The side's individual changesets never appear in the target's history.
///
/// `rebase` is deliberately NOT here. Rebasing the source onto the target is a different command
/// with its own conflict/continue/abort session (`repo::rebase`), and folding it into `merge` would
/// give one word two very different recovery stories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Merge,
    NoFastForward,
    FastForwardOnly,
    Squash,
}

impl Strategy {
    /// Parse the value a CLI flag carries. `None` is the default, `merge`.
    pub fn from_flag(s: Option<&str>) -> ZResult<Strategy> {
        match s {
            None | Some("merge") => Ok(Strategy::Merge),
            Some("no-ff") => Ok(Strategy::NoFastForward),
            Some("ff-only") => Ok(Strategy::FastForwardOnly),
            Some("squash") => Ok(Strategy::Squash),
            Some(other) => Err(bad(format!(
                "unknown merge strategy {:?}: expected merge, no-ff, ff-only or squash",
                other
            ))),
        }
    }
}

pub fn merge_branch(
    conn: &Connection,
    root: &Path,
    source: &str,
    target: &str,
    author: &str,
) -> ZResult<MergeOutcome> {
    merge_branch_with(conn, root, source, target, author, Strategy::Merge)
}

/// `merge_branch` with an explicit strategy. The plain one keeps its signature so every existing
/// caller - the review queue, `remote merge`, the JSON front end - keeps the behaviour it had.
pub fn merge_branch_with(
    conn: &Connection,
    root: &Path,
    source: &str,
    target: &str,
    author: &str,
    strategy: Strategy,
) -> ZResult<MergeOutcome> {
    merge_branch_with_resolutions(
        conn,
        root,
        source,
        target,
        author,
        strategy,
        &std::collections::HashMap::new(),
    )
}

/// `merge_branch_with`, but a path whose conflict was already resolved by a person takes the
/// resolved text instead of writing markers. An empty map is the ordinary merge.
pub fn merge_branch_with_resolutions(
    conn: &Connection,
    root: &Path,
    source: &str,
    target: &str,
    author: &str,
    strategy: Strategy,
    resolutions: &std::collections::HashMap<String, String>,
) -> ZResult<MergeOutcome> {
    let src_head = branch_head(conn, source)?;
    let tgt_head = branch_head(conn, target)?;

    let Some(src_head) = src_head else {
        return Ok(MergeOutcome {
            applied: Vec::new(),
            conflicts: Vec::new(),
            reports: Vec::new(),
            merge_changeset: None,
        });
    };
    if Some(src_head.clone()) == tgt_head {
        return Ok(MergeOutcome {
            applied: Vec::new(),
            conflicts: Vec::new(),
            reports: Vec::new(),
            merge_changeset: None,
        });
    }

    // Fast-forward when the target is already an ancestor of the source.
    if let Some(t) = &tgt_head {
        let tgt_anc = crate::store::ancestors(conn, t)?;
        if tgt_anc.contains(&src_head) {
            return Ok(MergeOutcome {
                applied: Vec::new(),
                conflicts: Vec::new(),
                reports: Vec::new(),
                merge_changeset: None,
            });
        }
        let src_anc = crate::store::ancestors(conn, &src_head)?;
        // `ff-only` exists to say "fast-forward or refuse", and this is the fast-forward.
        // `no-ff` and `squash` fall through to the changeset paths below even here - that is the
        // whole point of asking for them. Without this split, `--strategy no-ff` on a target that is
        // simply behind fast-forwarded, and the caller got the linear history it explicitly refused.
        if src_anc.contains(t) && matches!(strategy, Strategy::Merge | Strategy::FastForwardOnly) {
            // Target is behind: move the head and write the files the move brings in.
            //
            // The comment said "materialise the files" before the code did: it moved the head,
            // committed, and returned, so the branch pointed at the new changesets while the working
            // tree still held the old contents. `status` then reported every file the move brought in
            // as an uncommitted change and every file it removed as still present - a working tree that
            // contradicts its own branch, which is what a fast-forward merge exists to avoid.
            // The dirty check comes before the head moves, not after (#270).
            //
            // `restore_worktree` writes every tracked file of the incoming tree over the working
            // tree and deletes the tracked files it no longer names. An uncommitted edit to one of
            // those paths was destroyed here with no error: the merge reported success and the
            // edit was gone. Checking first means the refusal costs nothing, because nothing has
            // been written yet.
            //
            // The whole incoming tree, not just the paths that differ between the two trees.
            //
            // The narrower version - paths whose committed hash changed - was measured wrong on the
            // CLI: with `other.txt` identical in both trees and dirty on disk, the merge went
            // through and `restore_worktree` rewrote the file with the committed bytes anyway,
            // turning "edited-locally" into "keep". `restore_worktree` writes every tracked file it
            // finds, not only the ones that differ, so every dirty tracked file is at risk and the
            // guard has to say so.
            // The dirty check comes before the head moves, not after (#270).
            //
            // `restore_worktree` writes every tracked file of the incoming tree over the working
            // tree and deletes the tracked files it no longer names. An uncommitted edit to one of
            // those paths was destroyed here with no error: the merge reported success and the
            // edit was gone. Checking first means the refusal costs nothing, because nothing has
            // been written yet.
            //
            // The whole incoming tree, not just the paths that differ between the two trees. The
            // narrower version - paths whose committed hash changed - was measured wrong on the CLI:
            // with `other.txt` identical in both trees and dirty on disk, the merge went through and
            // `restore_worktree` rewrote the file with the committed bytes anyway, turning
            // "edited-locally" into "keep". It writes every tracked file it finds, not only the ones
            // that differ, so every dirty tracked file is at risk.
            let mut incoming: Vec<String> = crate::store::tree_at(conn, &src_head)?
                .into_iter()
                .map(|(p, _)| p)
                .collect();
            // And every path the CURRENT tree names (#429a).
            //
            // `restore_worktree` also deletes tracked files the new tree no longer mentions, so a
            // file only the old tree has is about to be removed - and it was never checked, because
            // it is absent from `incoming` by definition. An uncommitted edit to a file the branch
            // deleted was therefore destroyed by a fast-forward with no error, which is the same loss
            // #270 fixed for the overwrite half.
            if let Some(old_head) = crate::store::branch_head(conn, target)? {
                for (p, _) in crate::store::tree_at(conn, &old_head)? {
                    if !incoming.contains(&p) {
                        incoming.push(p);
                    }
                }
            }
            refuse_if_dirty(conn, root, target, &incoming)?;
            let tx = conn.unchecked_transaction()?;
            crate::store::set_branch_head(&tx, target, &src_head)?;
            tx.commit()?;
            // `restore_worktree`, not a hand-rolled write loop: it already knows how to remove the
            // paths the new tree no longer names, and writing a second version of that here would let
            // the two disagree about deletions.
            crate::repo::restore_worktree(conn, root, target)?;
            return Ok(MergeOutcome {
                applied: vec![src_head],
                conflicts: Vec::new(),
                reports: Vec::new(),
                merge_changeset: None,
            });
        }
    }

    // Past the fast-forward arms, a merge changeset would have to be written. `ff-only` said it did
    // not want one, so this is the refusal - before anything is written, so it costs nothing.
    if strategy == Strategy::FastForwardOnly {
        return Err(bad(format!(
            "{} is not an ancestor of {}, so this is not a fast-forward; \
             --strategy ff-only refuses to write a merge changeset",
            target, source
        )));
    }

    // `squash`: one changeset on the target holding the side's whole tree, with a SINGLE parent.
    // The side's commits never appear in the target's history, which is what a squash-merge means -
    // it is the same shape `git merge --squash` followed by one commit produces.
    if strategy == Strategy::Squash {
        return squash_into(conn, root, source, target, &src_head, &tgt_head, author);
    }

    let base = match &tgt_head {
        Some(t) => merge_base(conn, t, &src_head)?,
        None => None,
    };

    // Every path touched on either side relative to the base.
    let mut paths: Vec<String> = Vec::new();
    let src_anc = crate::store::ancestors(conn, &src_head)?;
    let tgt_anc: Vec<String> = match &tgt_head {
        Some(t) => crate::store::ancestors(conn, t)?,
        None => Vec::new(),
    };
    let base_set: std::collections::HashSet<String> = match &base {
        Some(b) => crate::store::ancestors(conn, b)?.into_iter().collect(),
        None => std::collections::HashSet::new(),
    };

    let collect = |ids: &[String],
                   exclude: &std::collections::HashSet<String>|
     -> ZResult<Vec<String>> {
        let mut out = std::collections::HashSet::new();
        let mut stmt = conn.prepare("SELECT path FROM changeset_files WHERE changeset_id = ?1")?;
        for id in ids {
            if exclude.contains(id) {
                continue;
            }
            let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
            for r in rows {
                out.insert(r?);
            }
        }
        Ok(out.into_iter().collect())
    };

    let mut all: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in collect(&src_anc, &base_set)? {
        all.insert(p);
    }
    for p in collect(&tgt_anc, &base_set)? {
        all.insert(p);
    }
    paths.extend(all);
    paths.sort();
    let shape_paths = paths.clone();
    refuse_if_path_shape_conflicts(root, &shape_paths, &[])?;

    let mut merged_files: Vec<(String, String)> = Vec::new();
    let mut merged_binary: Vec<(String, Vec<u8>)> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut conflicts: Vec<String> = Vec::new();
    let mut reports: Vec<crate::repo::conflict::ConflictReport> = Vec::new();

    for path in &paths {
        let base_hash = match &base {
            Some(b) => hash_at_point(conn, path, b)?,
            None => None,
        };
        let our_hash = match &tgt_head {
            Some(t) => hash_at_point(conn, path, t)?,
            None => None,
        };
        let their_hash = hash_at_point(conn, path, &src_head)?;
        let binary = [base_hash.as_ref(), our_hash.as_ref(), their_hash.as_ref()]
            .into_iter()
            .flatten()
            .any(|hash| {
                crate::store::get_object_bytes(conn, hash)
                    .map(|bytes| crate::support::attributes::is_binary(&bytes))
                    .unwrap_or(false)
            });
        if binary {
            let clean_hash = if our_hash == their_hash {
                our_hash.clone()
            } else if our_hash == base_hash {
                their_hash.clone()
            } else if their_hash == base_hash {
                our_hash.clone()
            } else {
                conflicts.push(path.clone());
                if let Some(hash) = their_hash {
                    write_conflict_copy_bytes(
                        root,
                        path,
                        &crate::store::get_object_bytes(conn, &hash)?,
                    )?;
                }
                continue;
            };
            if let Some(hash) = clean_hash {
                merged_binary.push((path.clone(), crate::store::get_object_bytes(conn, &hash)?));
            } else {
                removed.push(path.clone());
            }
            continue;
        }
        // Present or absent is a different question from empty or not empty, and this loop used to
        // conflate them: every `None` became `String::new()`, so a path one side deleted looked
        // exactly like a path one side replaced with nothing. A merge of a deletion against an
        // unchanged file then produced an empty file instead of the deletion, and the caller was told
        // the merge was clean.
        //
        // The three states are kept as `Option<String>` and resolved below, which is what
        // `cherry_pick` already did by looking at `new_hash` rather than at the text.
        let base_side: Option<String> = match &base {
            Some(b) => match hash_at_point(conn, path, b)? {
                Some(h) => Some(get_object(conn, &h)?),
                None => None,
            },
            None => None,
        };
        let our_side: Option<String> = match &tgt_head {
            Some(t) => match hash_at_point(conn, path, t)? {
                Some(h) => Some(get_object(conn, &h)?),
                None => None,
            },
            None => None,
        };
        let their_side: Option<String> = match hash_at_point(conn, path, &src_head)? {
            Some(h) => Some(get_object(conn, &h)?),
            None => None,
        };

        // One side removed the path and the other left it as the base had it: the answer is the
        // removal, not an empty file.
        //
        // "Left it as the base had it" is the whole condition. If the other side changed the file,
        // a delete/modify question has two defensible answers and this merges it as a conflict
        // rather than choosing. If the base did not have the path, the side that has it added it and
        // there is nothing to remove, which falls through to the ordinary three-way merge.
        if let Some(b) = &base_side {
            let ours_same = our_side.as_ref() == Some(b);
            let theirs_same = their_side.as_ref() == Some(b);
            if (their_side.is_none() && ours_same) || (our_side.is_none() && theirs_same) {
                removed.push(path.clone());
                continue;
            }
            if our_side.is_some() != their_side.is_some() && !ours_same && !theirs_same {
                conflicts.push(path.clone());
                // Their content, for the copy a person inspects while resolving.
                if let Some(theirs) = &their_side {
                    write_conflict_copy(root, path, theirs)?;
                }
                if let Some(rep) = crate::repo::conflict::report(
                    path,
                    b,
                    our_side.as_deref().unwrap_or(""),
                    their_side.as_deref().unwrap_or(""),
                ) {
                    reports.push(rep);
                }
                continue;
            }
        }

        let base_text = base_side.clone().unwrap_or_default();
        let our_text = our_side.clone().unwrap_or_default();
        let their_text = their_side.clone().unwrap_or_default();

        // A path absent on one side and present on the other is an add.
        let result = merge3(&base_text, &our_text, &their_text);
        if result.is_conflict() {
            if let Some(resolved) = resolutions.get(path) {
                // The caller showed this file's regions and chose a side for each. The resolution is
                // the text to land; it is not a marker file and must not create a conflict copy.
                merged_files.push((path.clone(), resolved.clone()));
                continue;
            }
            // Record the path and preserve their side before writing anything,
            // so a refused merge still leaves the other version recoverable.
            let theirs = match &result {
                MergeResult::Conflict { theirs, .. } => theirs.clone(),
                MergeResult::Clean(_) => String::new(),
            };
            // `ours` is what the file holds now; the caller needs both sides to
            // show a useful conflict message.
            let _ = result.ours();
            write_conflict_copy(root, path, &theirs)?;
            // Keep the structured report alongside the markers: markers for a
            // human, the report for an agent that has to decide.
            if let Some(rep) =
                crate::repo::conflict::report(path, &base_text, &our_text, &their_text)
            {
                reports.push(rep);
            }
            merged_files.push((path.clone(), result.text().to_string()));
            conflicts.push(path.clone());
        } else if result.text() != our_text || (base_side.is_none() && their_side.is_some()) {
            merged_files.push((path.clone(), result.text().to_string()));
        }
    }

    if !conflicts.is_empty() {
        // A clean-merged file in this list is about to be written over whatever is on disk, and the
        // conflict branch below returns before the dirty check that guards the landing path, so it
        // was never checked (#429c).
        //
        // The files WITH markers are exempt on purpose (`bench/conflicts.py` re-runs a merge over an
        // already-conflicted tree and must succeed; those markers are this tool's own output, not
        // somebody's uncommitted work). The clean ones are not.
        let clean_paths: Vec<String> = merged_files
            .iter()
            .map(|(p, _)| p.clone())
            .filter(|p| !conflicts.contains(p))
            .collect();
        refuse_if_dirty(conn, root, target, &clean_paths)?;
        for (path, bytes) in &merged_binary {
            super::diff::write_worktree_file(root, path, None, bytes)?;
        }
        // Write what we produced so the user can inspect it, but leave the head
        // alone: a conflicted merge is not a merge.
        for (path, text) in &merged_files {
            // Not a bare `fs::write`: a merge result written through a symlink lands in the link's
            // target, and a path from the tree can climb out (#427).
            super::diff::write_worktree_file(root, path, None, text.as_bytes())?;
        }
        return Ok(MergeOutcome {
            applied: Vec::new(),
            conflicts,
            reports,
            merge_changeset: None,
        });
    }

    // Record the merge as a changeset with two parents.
    //
    // Only a merge that lands can destroy work, so the dirty check lives here rather than before the
    // conflict block (#270). A conflicted merge writes the markers for the user to resolve and moves
    // nothing, which is why `bench/conflicts.py` runs a second merge over an already-conflicted tree
    // and must succeed: the first merge left markers on disk by design, and those markers are not
    // uncommitted work that a second merge would throw away.
    // Both halves of what this merge will do to the disk (#429b).
    //
    // `merged_files` is the write half. `removed` is the delete half: a path one side deleted and the
    // other left alone is `fs::remove_file`d after the commit, and it was never checked, so an
    // uncommitted edit to it was lost with the file and the merge reported success. #270 fixed the
    // overwrite case and this is the same loss one branch over.
    let mut merge_paths: Vec<String> = merged_files
        .iter()
        .map(|(p, _)| p.clone())
        .filter(|p| !resolutions.contains_key(p))
        .collect();
    for p in &removed {
        if !merge_paths.contains(p) {
            merge_paths.push(p.clone());
        }
    }
    let write_paths: Vec<String> = merged_files
        .iter()
        .map(|(p, _)| p.clone())
        .chain(merged_binary.iter().map(|(p, _)| p.clone()))
        .collect();
    refuse_if_path_shape_conflicts(root, &write_paths, &removed)?;
    refuse_if_dirty(conn, root, target, &merge_paths)?;

    let id = new_changeset_id(conn, &format!("merge {} into {}", source, target), author)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch)
         VALUES(?1, ?2, ?3, ?4, 'committed', ?5, ?6, ?7)",
        params![
            id,
            format!("merge {} into {}", source, target),
            author,
            now(),
            tgt_head,
            src_head,
            target
        ],
    )?;

    for (path, text) in &merged_files {
        let h = put_object(&tx, text)?;
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, NULL, ?3)",
            params![id, path, h],
        )?;
        let next_ver: i64 = tx.query_row(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM file_versions WHERE path = ?1",
            params![path],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![path, next_ver, h, id, now()],
        )?;
    }
    // A removal is a changeset file row with no new hash, which is how every other delete in this
    // codebase records one. Without this the path stayed in the tree: the merge reported clean, the
    // file was still there, and the branch it came from had already deleted it.
    for path in &removed {
        // The hash at the TARGET HEAD, not the newest row for this path anywhere in the database
        // (#314).
        //
        // `ORDER BY rowid DESC LIMIT 1` returned whichever branch touched the path most recently,
        // across the whole store. Usually that is the base, which is why this survived: a delete row
        // has a NULL `new_hash`, so the flatten fell back to nothing and `revert` used
        // `hash_at_point` at the parent anyway. But when another branch edited the file after the
        // base, this carried THAT branch's hash, and reverting a merge that deletes the file restored
        // the other branch's content instead of the pre-merge one. The head of the target is the
        // revision the merge started from, so it is the only correct answer.
        let old_hash: Option<String> = match &tgt_head {
            Some(head) => hash_at_point(&tx, path, head)?,
            None => None,
        };
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, ?3, NULL)",
            params![id, path, old_hash],
        )?;
    }
    crate::store::set_branch_head(&tx, target, &id)?;
    tx.commit()?;

    // Materialise the merged tree on disk.
    for (path, text) in &merged_files {
        super::diff::write_worktree_file(root, path, None, text.as_bytes())?;
    }
    // And take the removed ones off it, or the worktree contradicts the tree the branch now points
    // at. A missing file is not an error here: the base may have held the path while this worktree
    // never did.
    for path in &removed {
        let target_path = root.join(path);
        if crate::support::paths::is_removable_entry(&target_path) {
            fs::remove_file(&target_path)?;
        }
    }

    // `None`: a merge builds a tree from two sides, so this code does not know whether a path is
    // new. Saying "new" would take the fast path and drop the authors the existing rows hold.
    let touched: Vec<(String, String, Option<bool>)> = merged_files
        .iter()
        .map(|(p, t)| (p.clone(), hash_content(t), None))
        .collect();
    recompute_blame(conn, &touched)?;

    Ok(MergeOutcome {
        applied: vec![id.clone()],
        conflicts: Vec::new(),
        reports: Vec::new(),
        merge_changeset: Some(id),
    })
}

/// Apply the change one changeset made onto the current branch.
///
/// The three-way merge uses the changeset's own parent as the base, not the
/// merge base of two branches: the question is "what did this changeset change,
/// and does that change still apply here", which is exactly a diff against its
/// parent replayed on the target.
///
/// A cherry-pick never moves the source, and it records a new changeset on the
/// target rather than reusing the source id, because the same id on two branches
/// would make every history query ambiguous.
pub fn cherry_pick(
    conn: &Connection,
    root: &Path,
    source: &str,
    target: &str,
    author: &str,
) -> ZResult<MergeOutcome> {
    // Resolve the id: a branch name means its head, anything else is an id or tag.
    let source_id = crate::store::resolve_rev(conn, source)?.ok_or_else(|| {
        crate::support::error::Error::not_found(format!("no such changeset: {}", source))
    })?;

    let parent: Option<String> = conn
        .query_row(
            "SELECT parent FROM changesets WHERE id = ?1",
            params![source_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();

    let tgt_head = branch_head(conn, target)?;

    // The paths this changeset touched.
    let files: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, old_hash, new_hash FROM changeset_files
             WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(params![source_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if files.is_empty() {
        return Ok(MergeOutcome {
            applied: Vec::new(),
            conflicts: Vec::new(),
            reports: Vec::new(),
            merge_changeset: None,
        });
    }

    let mut picked: Vec<(String, Option<String>, String)> = Vec::new();
    let mut deleted: Vec<String> = Vec::new();
    let mut conflicts: Vec<String> = Vec::new();
    let mut reports: Vec<crate::repo::conflict::ConflictReport> = Vec::new();

    for (path, _old, new_hash) in &files {
        // What the file held before this changeset.
        // Kept as an Option, not collapsed to text: "the base did not have this path" is what tells
        // an addition from an unchanged empty file (#430).
        let base_hash = match &parent {
            Some(p) => hash_at_point(conn, path, p)?,
            None => None,
        };
        let base_text = match &base_hash {
            Some(h) => get_object(conn, h)?,
            None => String::new(),
        };
        // What the target branch holds now.
        let our_text = match &tgt_head {
            Some(t) => match hash_at_point(conn, path, t)? {
                Some(h) => get_object(conn, &h)?,
                None => String::new(),
            },
            None => String::new(),
        };
        // What the changeset made it.
        let their_text = match new_hash {
            Some(h) => get_object(conn, h)?,
            // A deletion: the change is "this path goes away".
            None => String::new(),
        };

        let result = merge3(&base_text, &our_text, &their_text);
        if result.is_conflict() {
            let theirs = match &result {
                MergeResult::Conflict { theirs, .. } => theirs.clone(),
                MergeResult::Clean(_) => String::new(),
            };
            // Preserve their side before anything is written, so a refused
            // cherry-pick still leaves the content recoverable.
            write_conflict_copy(root, path, &theirs)?;
            if let Some(rep) =
                crate::repo::conflict::report(path, &base_text, &our_text, &their_text)
            {
                reports.push(rep);
            }
            conflicts.push(path.clone());
            continue;
        }

        let text = result.text().to_string();
        if new_hash.is_none() && text.is_empty() {
            // The changeset removed this path and nothing re-added it.
            if our_text.is_empty() {
                // Already absent here: nothing to do, which is not a conflict.
                continue;
            }
            deleted.push(path.clone());
        } else if text != our_text || (base_hash.is_none() && new_hash.is_some()) {
            picked.push((path.clone(), new_hash.clone(), text));
        }
    }

    if !conflicts.is_empty() {
        // A conflicted pick is not a pick: the head stays where it was.
        return Ok(MergeOutcome {
            applied: Vec::new(),
            conflicts,
            reports,
            merge_changeset: None,
        });
    }

    if picked.is_empty() && deleted.is_empty() {
        return Ok(MergeOutcome {
            applied: Vec::new(),
            conflicts: Vec::new(),
            reports: Vec::new(),
            merge_changeset: None,
        });
    }

    // Refuse before anything is written (#426).
    //
    // `cherry_pick` wrote picked files and removed deleted ones with no check at all: the guard
    // existed in this file only on the two merge paths, so a standalone `gesta cherry-pick` on a
    // dirty tree overwrote and deleted uncommitted work and exited successfully. Same shape as the
    // fast-forward case of #270, one function over.
    //
    // `picked` and `deleted` are both known here and nothing has been written yet, so the guard goes
    // in front of the transaction rather than between it and the write loop. Checking later would
    // leave the history advanced with the disk refused, which is worse than either.
    let touched: Vec<String> = picked
        .iter()
        .map(|(p, _, _)| p.clone())
        .chain(deleted.iter().cloned())
        .collect();
    refuse_if_dirty(conn, root, target, &touched)?;

    let msg: String = conn
        .query_row(
            "SELECT message FROM changesets WHERE id = ?1",
            params![source_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "picked".to_string());

    let id = new_changeset_id(
        conn,
        &format!("pick {}: {}", &source_id[..source_id.len().min(14)], msg),
        author,
    )?;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch)
         VALUES(?1, ?2, ?3, ?4, 'committed', ?5, NULL, ?6)",
        params![
            id,
            format!("pick {}: {}", &source_id[..source_id.len().min(14)], msg),
            author,
            now(),
            tgt_head,
            target
        ],
    )?;

    for (path, _old_hash, text) in &picked {
        let h = put_object(&tx, text)?;
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, NULL, ?3)",
            params![id, path, h],
        )?;
        let next_ver: i64 = tx.query_row(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM file_versions WHERE path = ?1",
            params![path],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![path, next_ver, h, id, now()],
        )?;
    }
    for path in &deleted {
        // A deletion is recorded with a null hash, which is the same shape a
        // commit uses, so every history query already understands it.
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, NULL, NULL)",
            params![id, path],
        )?;
        tx.execute("DELETE FROM blame_ranges WHERE path = ?1", params![path])?;
    }
    crate::store::set_branch_head(&tx, target, &id)?;
    tx.commit()?;

    for (path, _hash, text) in &picked {
        super::diff::write_worktree_file(root, path, None, text.as_bytes())?;
    }
    for path in &deleted {
        let target_path = root.join(path);
        if crate::support::paths::is_removable_entry(&target_path) {
            fs::remove_file(&target_path)?;
        }
    }

    let touched: Vec<(String, String, Option<bool>)> = picked
        .iter()
        .map(|(p, _, t)| (p.clone(), hash_content(t), None))
        .collect();
    recompute_blame(conn, &touched)?;

    Ok(MergeOutcome {
        applied: vec![id.clone()],
        conflicts: Vec::new(),
        reports: Vec::new(),
        merge_changeset: Some(id),
    })
}

#[cfg(test)]
mod strategy_tests {
    use super::*;
    use crate::store::init_schema;

    /// A store with `main` and `feat` split from a common base, `feat` one commit ahead, and `main`
    /// holding a file of its own - the shape that exposes a squash that forgets the target's tree.
    fn diverged(tag: &str) -> (std::path::PathBuf, Connection) {
        let d = crate::support::scratch::scratch(&format!("gesta-strategy-{tag}")).unwrap();
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        std::fs::write(d.join("f.txt"), "base\n").unwrap();
        let base = crate::repo::create_changeset(&conn, &d, "base", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &base.id).unwrap();

        // The side: branch from base, add its own file.
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('feat', ?1, 1, 'main')",
            rusqlite::params![base.id],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "feat").unwrap();
        crate::repo::restore_worktree(&conn, &d, "feat").unwrap();
        std::fs::write(d.join("s.txt"), "side\n").unwrap();
        let side = crate::repo::create_changeset(&conn, &d, "side", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &side.id).unwrap();

        // And main: a file the side never saw. Switch through the command path, which records what
        // the disk last held and removes the side's file; setting the state and restoring by hand
        // leaves `s.txt` behind and commits it into main.
        crate::cli::branch::branch_switch(&conn, &d, "main").unwrap();
        std::fs::write(d.join("m.txt"), "mine\n").unwrap();
        let mine = crate::repo::create_changeset(&conn, &d, "mine", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &mine.id).unwrap();
        // The disk has to describe `main` before a merge runs, or the dirty guard refuses - correctly.
        crate::repo::restore_worktree(&conn, &d, "main").unwrap();
        (d, conn)
    }

    fn parents(conn: &Connection, branch: &str) -> (Option<String>, Option<String>) {
        let head: String = conn
            .query_row(
                "SELECT head FROM branches WHERE name = ?1",
                rusqlite::params![branch],
                |r| r.get(0),
            )
            .unwrap();
        conn.query_row(
            "SELECT parent, parent2 FROM changesets WHERE id = ?1",
            rusqlite::params![head],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn divergent_binary_add_conflicts_and_preserves_theirs_bytes() {
        let (d, conn) = diverged("binary-diverge");
        // Add same previously absent binary path independently on both branches.
        std::fs::write(d.join("asset.bin"), b"ours\0binary").unwrap();
        let our = crate::repo::create_changeset(&conn, &d, "ours binary", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &our.id).unwrap();
        crate::cli::branch::branch_switch(&conn, &d, "feat").unwrap();
        std::fs::write(d.join("asset.bin"), b"theirs\0binary").unwrap();
        let theirs = crate::repo::create_changeset(&conn, &d, "theirs binary", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &theirs.id).unwrap();
        crate::cli::branch::branch_switch(&conn, &d, "main").unwrap();

        let out = merge_branch(&conn, &d, "feat", "main", "t").unwrap();
        assert_eq!(out.conflicts, vec!["asset.bin"]);
        assert_eq!(
            std::fs::read(d.join("asset.bin.theirs")).unwrap(),
            b"theirs\0binary"
        );
        assert_eq!(std::fs::read(d.join("asset.bin")).unwrap(), b"ours\0binary");
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap(),
            Some(our.id)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn merge_refuses_file_directory_collision_without_moving_head_or_worktree() {
        let (d, conn) = diverged("shape");
        // Target holds `collision`; source adds `collision/child`, an impossible tree shape.
        std::fs::write(d.join("collision"), b"target-file").unwrap();
        let ours = crate::repo::create_changeset(&conn, &d, "target collision", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &ours.id).unwrap();
        crate::cli::branch::branch_switch(&conn, &d, "feat").unwrap();
        std::fs::create_dir_all(d.join("collision")).unwrap();
        std::fs::write(d.join("collision/child"), b"source-child").unwrap();
        let theirs = crate::repo::create_changeset(&conn, &d, "source collision", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &theirs.id).unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        crate::store::set_state(&conn, "checkout_head:main", &ours.id).unwrap();
        std::fs::remove_dir_all(d.join("collision")).unwrap();
        std::fs::write(d.join("collision"), b"target-file").unwrap();

        let before = crate::store::branch_head(&conn, "main").unwrap();
        let err = merge_branch(&conn, &d, "feat", "main", "t")
            .expect_err("path shape collision must refuse");
        assert!(format!("{err}").contains("refusing merge"));
        assert_eq!(crate::store::branch_head(&conn, "main").unwrap(), before);
        assert_eq!(std::fs::read(d.join("collision")).unwrap(), b"target-file");
        assert!(!d.join("collision/child").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn squash_lands_one_changeset_with_one_parent_and_keeps_the_target_s_files() {
        // #0.4. The first version of `squash_into` took the SIDE's tree verbatim, so squash-merging
        // `feat` into `main` deleted every file only `main` had - `m.txt` vanished from `ls HEAD` and
        // `status` reported nothing, because the branch really did stop naming it.
        //
        // `git merge --squash` produces the merged tree, not the side's tree: the side's changes
        // relative to the merge base, applied to the target. This is that, and the two files prove it.
        let (d, conn) = diverged("squash");
        let out = merge_branch_with(&conn, &d, "feat", "main", "t", Strategy::Squash).unwrap();
        assert!(!out.applied.is_empty(), "a squash has to land something");

        let tree: Vec<String> = crate::store::tree_at(
            &conn,
            crate::store::branch_head(&conn, "main")
                .unwrap()
                .as_deref()
                .unwrap(),
        )
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
        assert!(
            tree.contains(&"f.txt".to_string()),
            "the base file survives"
        );
        assert!(
            tree.contains(&"m.txt".to_string()),
            "the target's own file must survive a squash: {tree:?}"
        );
        assert!(
            tree.contains(&"s.txt".to_string()),
            "the side's file has to arrive: {tree:?}"
        );

        let (p, p2) = parents(&conn, "main");
        assert!(p.is_some(), "a squash has the target head as its parent");
        assert!(
            p2.is_none(),
            "a squash is NOT a merge: a second parent would put the side's changesets back in the              target's history, which is what squash exists to avoid"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ff_only_refuses_instead_of_writing_a_merge_changeset() {
        // `--strategy ff-only` exists to say "fast-forward or nothing". A refusal that arrives after
        // a merge changeset was written is not a refusal, so this checks the error AND that nothing
        // moved.
        let (d, conn) = diverged("ffonly");
        let before = crate::store::branch_head(&conn, "main").unwrap();
        let err = merge_branch_with(&conn, &d, "feat", "main", "t", Strategy::FastForwardOnly)
            .expect_err("main is not an ancestor of feat, so this is not a fast-forward");
        let msg = format!("{err}");
        assert!(
            msg.contains("not a fast-forward"),
            "the refusal has to say why: {msg}"
        );
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap(),
            before,
            "a refused ff-only must not move the branch"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn no_ff_writes_a_merge_changeset_even_when_a_fast_forward_is_possible() {
        // The whole point of `no-ff`: the caller asked for the merge shape and must get it. The first
        // version of the strategy split missed the fast-forward arm entirely, so `--strategy no-ff` on
        // a target that was simply behind fast-forwarded - the linear history it had refused.
        let d = crate::support::scratch::scratch("gesta-strategy-noff").unwrap();
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        std::fs::write(d.join("f.txt"), "base\n").unwrap();
        let base = crate::repo::create_changeset(&conn, &d, "base", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &base.id).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('feat', ?1, 1, 'main')",
            rusqlite::params![base.id],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "feat").unwrap();
        crate::repo::restore_worktree(&conn, &d, "feat").unwrap();
        std::fs::write(d.join("s.txt"), "side\n").unwrap();
        let side = crate::repo::create_changeset(&conn, &d, "side", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &side.id).unwrap();
        // The disk holds the side's tree here. Record that as main's checkout before restoring it,
        // so the removal step knows `s.txt` was tracked and removes it.
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        crate::store::set_state(&conn, "checkout_head:main", &side.id).unwrap();
        crate::repo::restore_worktree(&conn, &d, "main").unwrap();

        merge_branch_with(&conn, &d, "feat", "main", "t", Strategy::NoFastForward).unwrap();
        let (p, p2) = parents(&conn, "main");
        assert!(
            p.is_some() && p2.is_some(),
            "no-ff has to record both parents"
        );

        // And the control: the same shape under the default strategy fast-forwards.
        let d2 = crate::support::scratch::scratch("gesta-strategy-plain").unwrap();
        std::fs::create_dir_all(d2.join(".gesta")).unwrap();
        let c2 = crate::store::open_db(&d2).unwrap();
        init_schema(&c2).unwrap();
        c2.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&c2, "current_branch", "main").unwrap();
        std::fs::write(d2.join("f.txt"), "base\n").unwrap();
        let b2 = crate::repo::create_changeset(&c2, &d2, "base", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&c2, &b2.id).unwrap();
        c2.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('feat', ?1, 1, 'main')",
            rusqlite::params![b2.id],
        )
        .unwrap();
        crate::store::set_state(&c2, "current_branch", "feat").unwrap();
        crate::repo::restore_worktree(&c2, &d2, "feat").unwrap();
        std::fs::write(d2.join("s.txt"), "side\n").unwrap();
        let s2 = crate::repo::create_changeset(&c2, &d2, "side", "t")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&c2, &s2.id).unwrap();
        crate::store::set_state(&c2, "current_branch", "main").unwrap();
        crate::store::set_state(&c2, "checkout_head:main", &s2.id).unwrap();
        crate::repo::restore_worktree(&c2, &d2, "main").unwrap();
        merge_branch_with(&c2, &d2, "feat", "main", "t", Strategy::Merge).unwrap();
        let (q, q2) = parents(&c2, "main");
        assert!(
            q.is_some() && q2.is_none(),
            "a plain merge must still fast-forward here, got parents {q:?}/{q2:?}"
        );

        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
    }
}
