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

/// Append a conflict copy of a file so a failed merge never loses the other side.
///
/// `write_safe`, not `fs::write` (#427): the destination is derived from a repository path, so a
/// symlinked component on the way to it would put the copy outside the repository - and this is the
/// one write here whose path is not already a tracked file. `target_inside` covers the lexical half;
/// `write_safe` covers the links.
pub fn write_conflict_copy(root: &Path, path: &str, theirs: &str) -> ZResult<String> {
    let name = format!("{}.theirs", path);
    crate::repo::target_inside(root, &name)?;
    crate::support::safe_write::write_safe(root, &name, theirs.as_bytes())?;
    Ok(name)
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
pub fn merge_branch(
    conn: &Connection,
    root: &Path,
    source: &str,
    target: &str,
    author: &str,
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
        if src_anc.contains(t) {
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

    let mut merged_files: Vec<(String, String)> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut conflicts: Vec<String> = Vec::new();
    let mut reports: Vec<crate::repo::conflict::ConflictReport> = Vec::new();

    for path in &paths {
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
        // Write what we produced so the user can inspect it, but leave the head
        // alone: a conflicted merge is not a merge.
        for (path, text) in &merged_files {
            crate::support::safe_write::write_safe(root, path, text.as_bytes())?;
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
    let mut merge_paths: Vec<String> = merged_files.iter().map(|(p, _)| p.clone()).collect();
    for p in &removed {
        if !merge_paths.contains(p) {
            merge_paths.push(p.clone());
        }
    }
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
        // `write_safe`, not `fs::write` (#427): a tracked symlink at this path must be replaced rather
        // than written through, exactly as `restore_worktree` does since #334. The plain write put the
        // merged content into whatever the link pointed at.
        crate::support::safe_write::write_safe(root, path, text.as_bytes())?;
    }
    // And take the removed ones off it, or the worktree contradicts the tree the branch now points
    // at. A missing file is not an error here: the base may have held the path while this worktree
    // never did.
    for path in &removed {
        let target_path = root.join(path);
        if target_path.exists() {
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
        // `write_safe`, not `fs::write` (#427): a tracked symlink at this path must be replaced rather
        // than written through, exactly as `restore_worktree` does since #334. The plain write put the
        // merged content into whatever the link pointed at.
        crate::support::safe_write::write_safe(root, path, text.as_bytes())?;
    }
    for path in &deleted {
        let target_path = root.join(path);
        if target_path.is_file() {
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
