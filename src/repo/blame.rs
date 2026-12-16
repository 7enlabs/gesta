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

type BlameRange = (i64, i64, String);

/// Encode the blame map a changeset wrote. Paths cannot contain NUL, so NUL separates fields and
/// records without escaping; ranges are `start,end,changeset;` joined inside one field.
fn encode_blame_map(map: &[(String, Vec<BlameRange>)]) -> String {
    let mut out = String::new();
    for (path, ranges) in map {
        out.push_str(path);
        out.push('\0');
        for (start, end, cs) in ranges {
            out.push_str(&format!("{start},{end},{cs};"));
        }
        out.push('\0');
    }
    out
}

fn decode_blame_map(text: &str) -> ZResult<Vec<(String, Vec<BlameRange>)>> {
    let mut out = Vec::new();
    if text.is_empty() {
        return Ok(out);
    }
    let mut parts = text.split('\0');
    while let Some(path) = parts.next() {
        if path.is_empty() {
            break;
        }
        let ranges_text = parts
            .next()
            .ok_or_else(|| bad("truncated derived blame value"))?;
        let mut ranges = Vec::new();
        for item in ranges_text.split(';') {
            if item.is_empty() {
                continue;
            }
            let mut fields = item.splitn(3, ',');
            let start: i64 = fields
                .next()
                .ok_or_else(|| bad("bad derived blame range"))?
                .parse()?;
            let end: i64 = fields
                .next()
                .ok_or_else(|| bad("bad derived blame range"))?
                .parse()?;
            let cs = fields
                .next()
                .ok_or_else(|| bad("bad derived blame range"))?
                .to_string();
            ranges.push((start, end, cs));
        }
        out.push((path.to_string(), ranges));
    }
    Ok(out)
}

/// Compute the ranges for one version of one path, without writing the projection.
fn compute_version_ranges(
    conn: &Connection,
    path: &str,
    hash: &str,
    this_id_hint: Option<&str>,
    known_new: bool,
    deleted: &std::collections::HashSet<String>,
    deleted_by_changeset: &mut std::collections::HashMap<String, bool>,
) -> ZResult<Option<Vec<BlameRange>>> {
    let current = match get_object(conn, hash) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    let cur_lines: Vec<&str> = current.lines().collect();

    let this_id: String = match this_id_hint {
        Some(id) => id.to_string(),
        None => conn.query_row(
            "SELECT fv.changeset_id FROM file_versions fv
             JOIN changesets cs ON cs.id = fv.changeset_id
             WHERE fv.path = ?1 AND fv.hash = ?2
             ORDER BY fv.version ASC LIMIT 1",
            params![path, hash],
            |r| r.get(0),
        )?,
    };

    if known_new && !deleted.contains(hash) {
        return Ok(Some(vec![(1, cur_lines.len().max(1) as i64, this_id)]));
    }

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
            if deleted_in_this_changeset
                && crate::repo::history::took_content_deleted_here(conn, &this_id, hash)?
            {
                crate::repo::history::rename_history(conn, path, 4)?
                    .into_iter()
                    .last()
                    .filter(|earlier| earlier != path)
                    .unwrap_or_else(|| path.to_string())
            } else {
                path.to_string()
            }
        }
    };

    let previous: Vec<String> = {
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
                out.push(cs.clone());
            }
        }
        out
    };

    let prev_hash: Option<String> = if blame_source == *path {
        let this_version: i64 = if this_id_hint.is_some() {
            conn.query_row(
                "SELECT MAX(version) FROM file_versions WHERE path = ?1 AND changeset_id = ?2",
                params![path, this_id],
                |r| r.get(0),
            )?
        } else {
            conn.query_row(
                "SELECT version FROM file_versions WHERE path = ?1 AND hash = ?2
                 ORDER BY version ASC LIMIT 1",
                params![path, hash],
                |r| r.get(0),
            )?
        };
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

    let mut owner: Vec<Option<String>> = vec![None; cur_lines.len()];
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
            if let Some(k) = candidates.iter().position(|k| !used[*k]) {
                let old_index = candidates.remove(k);
                owner[i] = previous.get(old_index).cloned();
                used[old_index] = true;
            }
        }
    }

    let mut ranges: Vec<BlameRange> = Vec::new();
    for (i, o) in owner.iter().enumerate() {
        let cs = o.clone().unwrap_or_else(|| this_id.clone());
        let line = (i + 1) as i64;
        match ranges.last_mut() {
            Some((_, end, last)) if *last == cs && *end == line - 1 => *end = line,
            _ => ranges.push((line, line, cs)),
        }
    }
    Ok(Some(ranges))
}

/// Write computed ranges into the indexed projection, touching only the suffix that changed.
fn apply_blame_ranges(conn: &Connection, path: &str, ranges: &[BlameRange]) -> ZResult<()> {
    if ranges.is_empty() {
        conn.execute("DELETE FROM blame_ranges WHERE path = ?1", params![path])?;
        return Ok(());
    }
    let stored: Vec<BlameRange> = {
        let mut stmt = conn.prepare(
            "SELECT start_line, end_line, changeset_id FROM blame_ranges
             WHERE path = ?1 ORDER BY start_line",
        )?;
        let rows = stmt
            .query_map(params![path], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    if stored == ranges {
        return Ok(());
    }
    let first_diff = (0..ranges.len().max(stored.len())).find(|k| ranges.get(*k) != stored.get(*k));
    let Some(first_diff) = first_diff else {
        return Ok(());
    };
    let lo = ranges
        .get(first_diff)
        .map(|r| r.0)
        .or_else(|| stored.get(first_diff).map(|r| r.0))
        .unwrap_or(1);
    conn.execute(
        "DELETE FROM blame_ranges WHERE path = ?1 AND end_line >= ?2",
        params![path, lo],
    )?;
    let mut stmt = conn.prepare(
        "INSERT INTO blame_ranges(path, start_line, end_line, changeset_id)
         VALUES(?1, ?2, ?3, ?4)",
    )?;
    for (start, end, cs_id) in ranges {
        if *end >= lo {
            stmt.execute(params![path, *start, *end, cs_id])?;
        }
    }
    Ok(())
}

/// The registered derived kind. Version 1 is the first blame encoding; a different computation
/// gets version 2 and a new key, so stored values and changesets are never rewritten.
pub struct BlameKind;

impl crate::repo::derived::DerivedKind for BlameKind {
    fn name(&self) -> &'static str {
        "blame"
    }

    fn version(&self) -> u32 {
        1
    }

    fn state(&self) -> crate::repo::derived::DerivedState {
        crate::repo::derived::DerivedState::Eager
    }

    fn compute(
        &self,
        ctx: &crate::repo::derived::DerivedCtx,
        _parent_values: &[String],
        change: &crate::repo::derived::DerivedChange,
    ) -> ZResult<String> {
        let conn = ctx.conn;
        let deleted: std::collections::HashSet<String> =
            if change.paths.iter().any(|p| matches!(p.prior, Some(false))) {
                crate::repo::history::deletions_in(conn, &change.changeset_id)?
            } else {
                Default::default()
            };
        let mut deleted_by_changeset = std::collections::HashMap::new();
        let mut map: Vec<(String, Vec<BlameRange>)> = Vec::new();
        for path_change in &change.paths {
            let Some(hash) = path_change.new_hash.as_deref() else {
                continue;
            };
            let ranges = compute_version_ranges(
                conn,
                &path_change.path,
                hash,
                Some(&change.changeset_id),
                matches!(path_change.prior, Some(false)),
                &deleted,
                &mut deleted_by_changeset,
            )?
            .unwrap_or_default();
            map.push((path_change.path.clone(), ranges));
        }
        Ok(encode_blame_map(&map))
    }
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
    let deleted: std::collections::HashSet<String> = Default::default();
    let ranges = compute_version_ranges(
        conn,
        path,
        hash,
        None,
        false,
        &deleted,
        deleted_by_changeset,
    )?;
    apply_blame_ranges(conn, path, ranges.as_deref().unwrap_or(&[]))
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
    if files.is_empty() {
        return Ok(());
    }
    let changeset_id: String = conn.query_row(
        "SELECT changeset_id FROM file_versions WHERE path = ?1
         ORDER BY version DESC LIMIT 1",
        params![&files[0].0],
        |r| r.get(0),
    )?;
    let change = crate::repo::derived::DerivedChange {
        changeset_id: changeset_id.clone(),
        // Blame needs only its parent values below; loading the parent ids here would add a
        // statement to every commit, and the statement-count gate says no.
        parents: Vec::new(),
        paths: files
            .iter()
            .map(|(path, hash, prior)| crate::repo::derived::ChangedPath {
                path: path.clone(),
                old_hash: None,
                new_hash: Some(hash.clone()),
                prior: *prior,
            })
            .collect(),
    };
    let kind = BlameKind;
    let parent_values = crate::repo::derived::stored_parent_values(conn, &kind, &changeset_id)?;
    let value = crate::repo::derived::compute_and_store(
        conn,
        &kind,
        &changeset_id,
        &change,
        &parent_values,
    )?;
    for (path, ranges) in decode_blame_map(&value)? {
        apply_blame_ranges(conn, &path, &ranges)?;
    }
    Ok(())
}
