//! Every line to the changeset that wrote it.
//!
//! Split out of `repo/mod.rs` (#379). Blame is the store's own derived index over history, never
//! something a transfer carries, so every path that lands changesets has to rebuild it - which is
//! what #331 was about, six call sites discarding the error.
//!
//! Two ways in. `recompute_blame` compares the newest version against the one before it, which is
//! what a commit that appended one version needs. `rebuild_blame_chain` walks from the oldest
//! version forwards, which is what an import needs: the chain is written in one go, so the
//! incremental form finds nothing to inherit and attributes the whole file to the last changeset.

use super::*;

/// Rebuild blame for the given files.
///
/// Lines are matched by sequence (longest common subsequence against each older
/// version), not by content set, so a line that duplicates another line keeps
/// its own author and a moved line keeps the author who wrote it.
/// Rebuild blame for the given files, starting from the blame already stored for
/// the previous version of each file.
///
/// The earlier version walked the whole version history on every commit, so the
/// nth commit to a file read n versions and total work grew with the square of
/// the edit count. Measured on a 200 line file: 9 ms at 10 versions, 131 ms at
/// 120. Only two versions are needed: lines that survived keep the owner they
/// had, lines that appeared belong to the commit being made.
/// Rebuild blame for one path by walking its whole version chain, oldest first.
///
/// `recompute_blame` compares the newest version against the one before it, which is what a commit
/// that appended one version needs. An import writes the entire chain in one go, so when that
/// function runs the previous version has no blame rows yet, every line of the newest version finds
/// nothing to inherit, and the whole file is attributed to the last changeset that touched it.
///
/// Walking from the oldest version forwards fixes that: each step inherits from a chain that has
/// already been computed. The per-step comparison is the same one `recompute_blame` uses, so there is
/// one implementation of how blame propagates and this only decides the order.
/// Rebuild one path's blame.
///
/// Kept as the single-path entry point: a commit touches one file and has no second path to share a
/// deletion answer with, so a fresh map is the right one. `rebuild_all_blame` calls the `_with` form
/// because it has thousands of paths and one answer per changeset.
// Only the tests call this today: `recompute_blame` rebuilds through the `_with` form, and so does a
// full rebuild. It stays because it is the shape the tests exercise (one path, one map) and because a
// caller rebuilding one path is a real case that would otherwise have to build a map to ask.
#[cfg_attr(not(test), allow(dead_code))]
pub fn rebuild_blame_chain(conn: &Connection, path: &str) -> ZResult<()> {
    let mut deleted_by_changeset = std::collections::HashMap::new();
    rebuild_blame_chain_with(conn, path, &mut deleted_by_changeset)
}

/// Rebuild one path's blame, sharing the per-changeset deletion answers with the caller.
fn rebuild_blame_chain_with(
    conn: &Connection,
    path: &str,
    deleted_by_changeset: &mut std::collections::HashMap<String, bool>,
) -> ZResult<()> {
    let versions: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(
            "SELECT version, hash FROM file_versions WHERE path = ?1 ORDER BY version ASC",
        )?;
        let rows = stmt.query_map(params![path], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if versions.is_empty() {
        return Ok(());
    }

    // Clearing and rebuilding are one write. The `DELETE` used to run on its own, so a failure
    // partway through the rebuild left the path with no blame at all: worse than the stale rows it
    // had, because `blame` then had nothing to answer with and nothing said so. A savepoint nests
    // inside a caller's transaction, which `BEGIN` cannot do (#96).
    conn.execute_batch("SAVEPOINT rebuild_blame_chain")?;
    let outcome = rebuild_blame_chain_inner(conn, path, &versions, deleted_by_changeset);
    match outcome {
        Ok(()) => {
            conn.execute_batch("RELEASE rebuild_blame_chain")?;
            Ok(())
        }
        Err(e) => {
            // Put the previous blame back exactly as it was: a failed rebuild leaves the old rows.
            let _ = conn.execute_batch("ROLLBACK TO rebuild_blame_chain");
            let _ = conn.execute_batch("RELEASE rebuild_blame_chain");
            Err(e)
        }
    }
}

fn rebuild_blame_chain_inner(
    conn: &Connection,
    path: &str,
    versions: &[(i64, String)],
    deleted_by_changeset: &mut std::collections::HashMap<String, bool>,
) -> ZResult<()> {
    // Clear first: a chain built on top of half-written rows attributes lines to whatever was there.
    conn.execute("DELETE FROM blame_ranges WHERE path = ?1", params![path])?;

    for (_version, hash) in versions {
        // One step: this version against the rows the previous step wrote. `recompute_blame` reads
        // the newest `file_versions` row, so the chain is walked by asking it at each position and
        // letting it inherit from what is already stored.
        recompute_blame_at(conn, path, hash, deleted_by_changeset)?;
    }
    Ok(())
}

/// Attribute one version of a path, inheriting from whatever blame rows already exist.
///
/// This is the body of the per-path step in `recompute_blame`, split out so a chain walk can call it
/// with whichever version it is on rather than always the newest.
fn recompute_blame_at(
    conn: &Connection,
    path: &str,
    hash: &str,
    deleted_by_changeset: &mut std::collections::HashMap<String, bool>,
) -> ZResult<()> {
    let current = match get_object(conn, hash) {
        Ok(text) => text,
        Err(_) => {
            // A binary file has no lines to attribute.
            return Ok(());
        }
    };
    let cur_lines: Vec<&str> = current.lines().collect();

    // The changeset that wrote this version, found by the hash rather than by "newest", because a
    // chain walk is not always on the newest one.
    let (this_id, this_author, this_ts): (String, String, i64) = conn.query_row(
        "SELECT cs.id, cs.author, cs.created_at
         FROM file_versions fv JOIN changesets cs ON cs.id = fv.changeset_id
         WHERE fv.path = ?1 AND fv.hash = ?2
         ORDER BY fv.version ASC LIMIT 1",
        params![path, hash],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;

    // What the previous step attributed, one entry per line.
    //
    // The rows for this path are the normal case. When there are none, the lines came from a file
    // that was renamed here, and reading only this path's rows attributes every surviving line to
    // the commit that moved the file rather than the one that wrote the code.
    //
    // The rename is found through `rename_history`, which walks the chain the same way `gesta
    // history` does. Writing a second detector here would let the two commands disagree about what
    // counts as a rename, and the disagreement would only show up on a file old enough to matter.
    let blame_source: String = {
        let has_rows: bool = conn
            .query_row(
                "SELECT 1 FROM blame_ranges WHERE path = ?1 LIMIT 1",
                params![path],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if has_rows {
            path.to_string()
        } else {
            // The chain starts at this path and walks backwards, so the name the lines came
            // from is the last entry. Taking the first returns the path itself, which looks
            // harmless and silently puts every caller back on the branch with no previous
            // version: one version means nothing to diff against, and every line is attributed
            // to the rename.
            // Only ask when this changeset deleted something, which is the only shape a rename can
            // have.
            //
            // A rename is one path losing its content and another gaining it, in one changeset
            // (`detect_renames` splits exactly that way). A changeset that deletes nothing cannot
            // hold a rename, so asking `rename_history` there answers "no" at the price of re-reading
            // the changeset and scoring content against every file in it.
            //
            // Measured on an import of 20,000 files in one commit: the unconditional call cost **323
            // seconds of a 337 second rebuild**, 20,000 calls with 20,000 "no" answers.
            //
            // Answered from a map rather than by querying, because the answer belongs to the
            // changeset and not to the path. An import that brings a whole tree in one commit puts
            // every path in one changeset, so asking per path runs the same query 20,000 times and
            // each run scans that changeset's whole row set: measured 21,092 ms of a 28,850 ms
            // rebuild at 20,000 files, for one distinct answer.
            let deleted_in_this_changeset: bool = match deleted_by_changeset.get(&this_id) {
                Some(v) => *v,
                None => {
                    let v = conn
                        .query_row(
                            "SELECT 1 FROM changeset_files
                              WHERE changeset_id = ?1 AND new_hash IS NULL LIMIT 1",
                            params![this_id],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some();
                    deleted_by_changeset.insert(this_id.clone(), v);
                    v
                }
            };
            if !deleted_in_this_changeset {
                // No deletion here, so no rename here. The name the lines came from is this path.
                path.to_string()
            } else {
                crate::repo::history::rename_history(conn, path, 4)?
                    .into_iter()
                    .last()
                    .filter(|earlier| earlier != path)
                    .unwrap_or_else(|| path.to_string())
            }
        }
    };

    let previous: Vec<(String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT start_line, end_line, changeset_id FROM blame_ranges
             WHERE path = ?1 ORDER BY start_line ASC",
        )?;
        let ranges = stmt
            .query_map(params![blame_source], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for (start, end, cs) in ranges {
            for _ in start..=end {
                out.push((cs.clone(), String::new(), 0i64));
            }
        }
        out
    };

    // The version immediately older than this one, by version number rather than by offset from the
    // newest: in a chain walk the newest is not the reference point.
    // Where the content came from, which is not always this path.
    //
    // Two shapes need different answers and the difference is the whole point:
    //
    // - an ordinary edit: this path's own previous version, one number below the newest
    // - a rename: the renamed file's last version, because this path has exactly one version and
    //   there is nothing below it. Asking for "the version older than this one" on a one-version
    //   path returns nothing, `old_lines` comes back empty, and every surviving line is attributed
    //   to the commit that moved the file rather than the one that wrote it.
    let prev_hash: Option<String> = if blame_source == *path {
        let this_version: i64 = conn.query_row(
            "SELECT version FROM file_versions WHERE path = ?1 AND hash = ?2 ORDER BY version ASC LIMIT 1",
            params![path, hash],
            |r| r.get(0),
        )?;
        conn.query_row(
            "SELECT hash FROM file_versions WHERE path = ?1 AND version < ?2
             ORDER BY version DESC LIMIT 1",
            params![path, this_version],
            |r| r.get(0),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT hash FROM file_versions WHERE path = ?1 ORDER BY version DESC LIMIT 1",
            params![blame_source],
            |r| r.get(0),
        )
        .optional()?
    };
    let old_lines: Vec<String> = match prev_hash {
        Some(h) => get_object(conn, &h)
            .map(|t| t.lines().map(|l| l.to_string()).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };

    // The two matching passes, unchanged from the single-step version.
    let mut owner: Vec<Option<(String, String, i64)>> = vec![None; cur_lines.len()];
    let mut used = vec![false; old_lines.len()];
    let mut j = 0usize;
    for (i, line) in cur_lines.iter().enumerate() {
        let mut k = j;
        while k < old_lines.len() {
            if !used[k] && &old_lines[k] == line {
                owner[i] = previous.get(k).cloned();
                used[k] = true;
                j = k + 1;
                break;
            }
            k += 1;
        }
    }
    let mut by_content: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    for (k, line) in old_lines.iter().enumerate() {
        if !used[k] {
            by_content.entry(line.as_str()).or_default().push(k);
        }
    }
    for i in 0..cur_lines.len() {
        if owner[i].is_some() {
            continue;
        }
        if let Some(cands) = by_content.get_mut(cur_lines[i]) {
            if let Some(k) = cands.pop() {
                if !used[k] {
                    owner[i] = previous.get(k).cloned();
                    used[k] = true;
                }
            }
        }
    }

    // Anything still unattributed was written by this version.
    let mut ranges: Vec<(i64, i64, String)> = Vec::new();
    for (i, o) in owner.iter().enumerate() {
        let cs = match o {
            Some((id, _, _)) if !id.is_empty() => id.clone(),
            _ => this_id.clone(),
        };
        let line = (i + 1) as i64;
        match ranges.last_mut() {
            Some((_, end, last)) if *last == cs && *end == line - 1 => *end = line,
            _ => ranges.push((line, line, cs)),
        }
    }
    conn.execute("DELETE FROM blame_ranges WHERE path = ?1", params![path])?;
    let mut ins = conn.prepare(
        "INSERT INTO blame_ranges(path, start_line, end_line, changeset_id) VALUES(?1,?2,?3,?4)",
    )?;
    for (start, end, cs) in ranges {
        ins.execute(params![path, start, end, cs])?;
    }
    let _ = (this_author, this_ts);
    Ok(())
}

/// Rebuild blame for every path the store holds a newest version of.
///
/// A commit already knows which files it touched and calls `recompute_blame` with that list. An
/// import does not: it writes a whole history at once, and nothing in that path collects the per-file
/// list a commit would. Reading the store's own answer for "newest version of each path" is the same
/// question asked once instead of per file, and it is what makes `blame` work on imported history.
///
/// `history` worked on imported repositories and `blame` did not, because only one of them reads
/// `file_versions`. The lines a reader wants attributed were never computed.
/// The state key that says one path's blame has not been built yet.
fn pending_key(path: &str) -> String {
    format!("blame_pending:{path}")
}

/// Mark every path that has a version as needing a blame rebuild.
///
/// A deep import used to finish with `rebuild_all_blame`, which walks every path's whole version
/// chain: 20,000 files over 20 commits spent 447 seconds there, 93% of the import. The rows are
/// derived data, and a reader only ever asks about one path, so the import records that the work is
/// owed and the answer is built when the question is asked. This is not the old lazy blame that
/// answered "never committed": `ensure_blame` runs before any reader, so the first `blame` on a file
/// pays for that file and answers.
pub fn mark_blame_pending(conn: &Connection) -> ZResult<usize> {
    let paths: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT path FROM file_versions")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if paths.is_empty() {
        return Ok(0);
    }
    // One transaction, so ten thousand markers cost one commit rather than ten thousand.
    conn.execute_batch("SAVEPOINT blame_pending")?;
    for path in &paths {
        crate::store::set_state(conn, &pending_key(path), "1")?;
    }
    conn.execute_batch("RELEASE blame_pending")?;
    Ok(paths.len())
}

/// Build a path's blame if an import left it owed, then answer from the rows.
///
/// Every command that reads `blame_ranges` calls this first. A path with no file version has no
/// pending marker, so "never committed" still means exactly that.
pub fn ensure_blame(conn: &Connection, path: &str) -> ZResult<()> {
    let key = pending_key(path);
    if crate::store::get_state(conn, &key)?.is_none() {
        return Ok(());
    }
    rebuild_blame_chain(conn, path)?;
    conn.execute("DELETE FROM repo_state WHERE key = ?1", params![key])?;
    Ok(())
}

pub fn rebuild_all_blame(conn: &Connection) -> ZResult<usize> {
    let paths: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT path FROM file_versions ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    // Rebuilding nothing is a different outcome from rebuilding the history, and every caller
    // discards the count. A store that holds changesets but has no `file_versions` rows rebuilds
    // zero paths and reports success, and the result is exactly the symptom the rebuild exists to
    // prevent: files answering "never committed". Say it once here rather than at five call sites.
    if paths.is_empty() {
        let changesets: i64 =
            conn.query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))?;
        if changesets > 0 {
            eprintln!(
                "gesta: rebuilt blame for 0 paths, but the store holds {} changeset(s); \
                 blame will answer \"never committed\" until file_versions is populated",
                changesets
            );
        }
    }
    // One answer per changeset, not one per path. The map lives for the whole rebuild because a
    // path's changeset is asked about once for every path that changeset touched.
    let mut deleted_by_changeset: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    for p in &paths {
        rebuild_blame_chain_with(conn, p, &mut deleted_by_changeset)?;
    }
    // A full rebuild has just built every path the markers name, so they are paid.
    conn.execute(
        "DELETE FROM repo_state WHERE key LIKE 'blame_pending:%'",
        [],
    )?;
    Ok(paths.len())
}

pub fn recompute_blame(conn: &Connection, files: &[(String, String, Option<bool>)]) -> ZResult<()> {
    // Deleted content for the whole changeset, read once - and only when the changeset holds any
    // deletions at all.
    //
    // Reading the set unconditionally made a short commit read a long history's rows: the
    // statement count for one changed file grew from 66 to 91 as the history went from 10 to 300
    // changesets, which `committing_after_a_long_history_runs_the_same_statements` caught. The
    // existence test below is one indexed row.
    let deleted: std::collections::HashSet<String> = {
        let any_new = files
            .iter()
            .any(|(_, _, prior)| matches!(prior, Some(false)));
        if !any_new {
            Default::default()
        } else {
            let id: Option<String> = conn
                .query_row(
                    "SELECT changeset_id FROM file_versions WHERE path = ?1
                     ORDER BY version DESC LIMIT 1",
                    params![&files[0].0],
                    |r| r.get(0),
                )
                .optional()?;
            match id {
                Some(id) => crate::repo::history::deletions_in(conn, &id)?,
                None => Default::default(),
            }
        }
    };
    for (path, hash, had_prior_version) in files {
        // A binary file has no lines, so there is nothing to attribute. Asking for it as text
        // failed the whole commit with a message about UTF-8, which stopped any repository
        // holding an image from taking a snapshot at all.
        let current = match get_object(conn, hash) {
            Ok(text) => text,
            Err(_) => {
                conn.execute("DELETE FROM blame_ranges WHERE path = ?1", params![path])?;
                continue;
            }
        };
        let cur_lines: Vec<&str> = current.lines().collect();

        // The commit that put this version in place. A file always has a version
        // row by the time blame runs; a missing one is a broken store, not a
        // case to paper over with a default.
        let (this_id, this_author, this_ts): (String, String, i64) = conn.query_row(
            "SELECT cs.id, cs.author, cs.created_at
             FROM file_versions fv JOIN changesets cs ON cs.id = fv.changeset_id
             WHERE fv.path = ?1 ORDER BY fv.version DESC LIMIT 1",
            params![path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;

        // A path with no earlier version and no name it could have come from is entirely owned by
        // this commit, so there is nothing to match against and nothing to compare with.
        //
        // This is the shape of a large commit. Changesets of 20,000 new files went from 20,921 ms to
        // 1,172 ms, and 100,000 files commit in 5,754 ms; before, 100,000 did not finish at all.
        // The general path pays six statements per file - the previous version, its blame rows, the
        // stored ranges, then a delete and an insert - to discover that every line belongs to the
        // commit it is already writing.
        // `Some(false)` means the caller knows this path is new; `None` means it does not know and
        // the general path must run. Merge and cherry-pick pass `None` on purpose: they build a
        // tree from two sides and claiming "new" there would drop the authors the old rows hold.
        let known_new = matches!(had_prior_version, Some(false));
        if known_new && !deleted.contains(hash.as_str()) {
            let lines = cur_lines.len().max(1);
            conn.execute("DELETE FROM blame_ranges WHERE path = ?1", params![path])?;
            conn.execute(
                "INSERT INTO blame_ranges(path, start_line, end_line, changeset_id)
                 VALUES(?1, 1, ?2, ?3)",
                params![path, lines as i64, &this_id],
            )?;
            continue;
        }

        // Where the lines came from. Normally this path. When this path is new and has no blame of
        // its own, the lines arrived through a rename, and the rows to inherit are the ones the old
        // name still holds.
        //
        // `rename_history` is the same walk `gesta history` prints, so both commands agree about
        // what counts as a rename. It returns this path first and the names it came from after, so
        // the oldest is the last entry - taking the first would return the path itself and put the
        // reader straight back on the one-version branch this block exists to avoid.
        let blame_source: String = {
            let has_rows: bool = conn
                .query_row(
                    "SELECT 1 FROM blame_ranges WHERE path = ?1 LIMIT 1",
                    params![path],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if has_rows {
                path.to_string()
            } else if crate::repo::history::took_content_deleted_here(conn, &this_id, hash)? {
                // The expensive walk only when the changeset that wrote this version also deleted
                // a file with the same content, which is what a rename looks like from here.
                //
                // Running it unconditionally cost 87-94% of a large commit's time: a changeset of
                // 4,000 new files spent 3,966 ms in walks whose answer was always "no rename".
                crate::repo::history::rename_history(conn, path, 4)?
                    .into_iter()
                    .last()
                    .filter(|earlier| earlier != path)
                    .unwrap_or_else(|| path.to_string())
            } else {
                path.to_string()
            }
        };

        // Blame comes back as ranges, and the match below walks two sequences line by line, so
        // the ranges are expanded here. Line order is what lets that walk run forward instead of
        // searching, and a range always covers consecutive lines.
        let previous: Vec<(String, String, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT b.start_line, b.end_line, b.changeset_id, c.author, c.created_at
                 FROM blame_ranges b JOIN changesets c ON c.id = b.changeset_id
                 WHERE b.path = ?1 ORDER BY b.start_line ASC",
            )?;
            let ranges = stmt
                .query_map(params![blame_source], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out = Vec::new();
            for (start, end, cs, author, ts) in ranges {
                for _ in start..=end {
                    out.push((cs.clone(), author.clone(), ts));
                }
            }
            out
        };
        // `previous` is one entry per line of the previous version, which is what the two matching
        // passes index by line number. It is built by expanding ranges rather than by cloning per
        // line, so a file written in one commit costs one range and one pass, not one range and
        // N clones.

        // The version the lines came from. On an ordinary edit that is the version before this one;
        // after a rename it is the old name's last version, because this path has exactly one and
        // there is nothing below it.
        let prev_hash: Option<String> = if blame_source == *path {
            conn.query_row(
                "SELECT hash FROM file_versions WHERE path = ?1
                 ORDER BY version DESC LIMIT 1 OFFSET 1",
                params![path],
                |r| r.get(0),
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT hash FROM file_versions WHERE path = ?1 ORDER BY version DESC LIMIT 1",
                params![blame_source],
                |r| r.get(0),
            )
            .optional()?
        };
        let old_lines: Vec<String> = match prev_hash {
            Some(h) => get_object(conn, &h)
                .map(|s| s.lines().map(|l| l.to_string()).collect())
                .unwrap_or_default(),
            None => Vec::new(),
        };

        // Two passes. The first matches lines in order, which covers the common
        // case and cannot attribute a line to an earlier position than the
        // previous match. The second looks for the leftovers anywhere in the old
        // version, so a moved line keeps the author who wrote it instead of being
        // handed to whoever moved it.
        let mut owner: Vec<Option<(String, String, i64)>> = vec![None; cur_lines.len()];
        let mut used = vec![false; old_lines.len()];
        let mut j = 0usize;
        for (i, line) in cur_lines.iter().enumerate() {
            let mut k = j;
            while k < old_lines.len() {
                if !used[k] && &old_lines[k] == line {
                    owner[i] = previous.get(k).cloned();
                    used[k] = true;
                    j = k + 1;
                    break;
                }
                k += 1;
            }
        }
        // Second pass: a line that moved keeps its author. The old version is indexed by content
        // once, so each unmatched line costs a lookup rather than a scan of the whole file. The
        // scan it replaces was quadratic, and on a file with ten thousand lines that was the
        // difference between a commit that costs 13 ms and one that costs 47.
        let mut by_content: std::collections::HashMap<&str, Vec<usize>> =
            std::collections::HashMap::new();
        for (k, old_line) in old_lines.iter().enumerate() {
            if !used[k] {
                by_content.entry(old_line.as_str()).or_default().push(k);
            }
        }
        for (i, line) in cur_lines.iter().enumerate() {
            if owner[i].is_some() {
                continue;
            }
            if let Some(candidates) = by_content.get_mut(line) {
                // Take the first entry that this commit has not already claimed. A moved line
                // appears once in the old version, so the list is short in the common case.
                if let Some(k) = candidates.iter().position(|k| !used[*k]) {
                    let old_index = candidates.remove(k);
                    owner[i] = previous.get(old_index).cloned();
                    used[old_index] = true;
                }
            }
        }

        // Whatever is still unowned was introduced by this commit.
        let fallback = (this_id.clone(), this_author.clone(), this_ts);
        let owner: Vec<(String, String, i64)> = owner
            .into_iter()
            .map(|o| o.unwrap_or_else(|| fallback.clone()))
            .collect();

        // The new blame is written as ranges, and only the ranges that differ from the stored ones
        // are written. Deleting the file's whole blame and rewriting it cost 34 ms on a ten thousand
        // line file, every commit, which is why a commit got slower as a file grew.
        //
        // Comparing line by line against the previous version would be wrong: removing one line
        // shifts every line after it, so index i in the new file is a different line than index i in
        // the old one. The comparison is between the old ranges and the new ones instead, which is
        // what the table actually holds.
        let mut ranges: Vec<(usize, usize, String)> = Vec::new();
        let mut i = 0usize;
        while i < owner.len() {
            let (cs_id, _, _) = &owner[i];
            let start = i;
            let mut end = i;
            while end + 1 < owner.len() && &owner[end + 1].0 == cs_id {
                end += 1;
            }
            ranges.push((start + 1, end + 1, cs_id.clone()));
            i = end + 1;
        }

        // The stored ranges, in the same shape.
        let stored: Vec<(usize, usize, String)> = {
            let mut stmt = conn.prepare(
                "SELECT start_line, end_line, changeset_id FROM blame_ranges
                 WHERE path = ?1 ORDER BY start_line",
            )?;
            let rows = stmt
                .query_map(params![path], |r| {
                    Ok((
                        r.get::<_, i64>(0)? as usize,
                        r.get::<_, i64>(1)? as usize,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        if stored == ranges {
            // Identical content with identical ownership. Nothing to write, which is the common case
            // for a file that was touched but not changed.
            return Ok(());
        }

        // The span covered by the ranges that differ. A range present in one list and not the other
        // is inside it, so deleting the span and rewriting it leaves both lists in agreement.
        let first_diff =
            (0..ranges.len().max(stored.len())).find(|k| ranges.get(*k) != stored.get(*k));
        let Some(first_diff) = first_diff else {
            return Ok(());
        };
        // From the first difference to the end, the two lists can differ in boundaries as well as
        // owners, so the rewrite reaches to the end of the file. A prefix that matches exactly is
        // left alone, which is what makes the cost follow the change rather than the file: appending
        // one line leaves every earlier range untouched.
        let lo = ranges
            .get(first_diff)
            .map(|r| r.0)
            .or_else(|| stored.get(first_diff).map(|r| r.0))
            .unwrap_or(1);

        conn.execute(
            "DELETE FROM blame_ranges WHERE path = ?1 AND end_line >= ?2",
            params![path, lo as i64],
        )?;
        let mut stmt = conn.prepare(
            "INSERT INTO blame_ranges(path, start_line, end_line, changeset_id)
             VALUES(?1, ?2, ?3, ?4)",
        )?;
        for (start, end, cs_id) in &ranges {
            if *end >= lo {
                stmt.execute(params![path, *start as i64, *end as i64, cs_id])?;
            }
        }
    }
    Ok(())
}
