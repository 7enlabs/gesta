use super::*;

fn tree_lineage(conn: &Connection, changeset: &str) -> ZResult<Vec<String>> {
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cursor = Some(changeset.to_string());
    while let Some(id) = cursor {
        if !seen.insert(id.clone()) {
            break;
        }
        ids.push(id.clone());
        let parent: Option<Option<String>> = conn
            .query_row(
                "SELECT parent FROM changesets WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .optional()?;
        cursor = parent.flatten();
    }
    Ok(ids)
}

/// Which of `paths` the tree at `changeset` names.
///
/// `tree_at` answers "what is in this tree" and costs the whole tree: on the 97,399-path Linux import
/// it is **244 ms**. `status` needs the opposite question - are these missing paths in the tree the
/// disk was written from, so they were deleted rather than never checked out - and asking it with
/// `tree_at` meant building 97,399 rows to look at a handful.
///
/// Measured on that store: 0.8 ms for three paths.
///
/// It reads through `changeset_files` over the reachable changesets, exactly as `tree_at` does, rather
/// than through the overlay tables. The first version used the overlay and disagreed: a tree written
/// before the overlay existed has no `tree_delta` rows, and the helper answered two paths as absent
/// that the slow function called present. A faster answer that disagrees with the slow one is not a
/// speed-up.
///
/// **The paths are not all bound as parameters.** A caller can pass every path in the repository:
/// when a working tree is deleted wholesale, `status` finds all 100,000 of them missing, and 100,000
/// bound parameters exceed SQLite's variable limit (`bench/status_breakdown.py` deletes the tree on
/// purpose and caught exactly that: `... AND cf.changeset_id IN (?)` reported as an error with 66,000
/// characters of `?` in it). `tree_at` never hit this because the only thing it binds is the changeset
/// list. Above `BOUND_LIMIT` the paths go through a temporary table; at or below it they are bound,
/// because that path measured 98 ms against 0 ms for the same three paths.
pub fn paths_in_tree(
    conn: &Connection,
    changeset: &str,
    paths: &[String],
) -> ZResult<std::collections::HashSet<String>> {
    use std::collections::{HashMap, HashSet};
    let mut out = HashSet::new();
    if paths.is_empty() {
        return Ok(out);
    }
    let reachable = tree_lineage(conn, changeset)?;
    if reachable.is_empty() {
        return Ok(out);
    }

    // The same ranking `tree_at` uses: distance from the changeset, newest first.
    let rank: HashMap<&str, usize> = reachable
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();

    // Two shapes, because the two callers differ by four orders of magnitude.
    //
    // A handful of paths - what `status` asks on a healthy tree, three on the Linux import - goes in
    // the WHERE clause: one statement, no temporary table, 0.8 ms measured. Every path in the
    // repository - what `status` asks when the working tree has been deleted, 100,000 of them - would
    // blow SQLite's variable limit bound as parameters, so those go through a temporary table.
    //
    // Both were needed: the bound version alone cost 98 ms on the three-path case (creating and
    // dropping a temp table for three rows), and the parameters alone failed outright at 100,000 with
    // `... AND cf.changeset_id IN (?)` and 66,000 characters of `?` in the error.
    let variable_limit =
        conn.limit(rusqlite::limits::Limit::SQLITE_LIMIT_VARIABLE_NUMBER)? as usize;
    let use_table = paths.len() > 500 || paths.len() >= variable_limit;
    let path_parameter_count = if use_table { 0 } else { paths.len() };
    let changeset_chunk_size = variable_limit.saturating_sub(path_parameter_count).max(1);
    if use_table {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS asked_path(path TEXT PRIMARY KEY);
             DELETE FROM asked_path;",
        )?;
        {
            let mut ins = tx.prepare("INSERT OR IGNORE INTO asked_path(path) VALUES(?1)")?;
            for p in paths {
                ins.execute(rusqlite::params![p])?;
            }
        }
        tx.commit()?;
    }

    // For each path, the row nearest the changeset decides: present when it names a new hash, absent
    // when that row is a deletion. Read changesets in bounded batches so this stays valid even when
    // SQLite was compiled or configured with a small variable limit.
    let mut best: HashMap<String, (usize, Option<String>)> = HashMap::new();
    for ids in reachable.chunks(changeset_chunk_size) {
        let sql = if use_table {
            format!(
                "SELECT cf.changeset_id, cf.path, cf.new_hash
                   FROM changeset_files cf
                   JOIN asked_path a ON a.path = cf.path
                  WHERE cf.changeset_id IN ({})",
                in_placeholders(ids.len())
            )
        } else {
            format!(
                "SELECT cf.changeset_id, cf.path, cf.new_hash
                   FROM changeset_files cf
                  WHERE cf.path IN ({}) AND cf.changeset_id IN ({})",
                in_placeholders(paths.len()),
                in_placeholders(ids.len())
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(paths.len() + ids.len());
        if !use_table {
            params.extend(paths.iter().map(|p| p as &dyn rusqlite::ToSql));
        }
        params.extend(ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        let rows = stmt.query_map(params.as_slice(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (cs, path, new_hash) = row?;
            let Some(&d) = rank.get(cs.as_str()) else {
                continue;
            };
            let entry = best.entry(path).or_insert((usize::MAX, None));
            if d < entry.0 {
                *entry = (d, new_hash);
            }
        }
    }
    if use_table {
        conn.execute_batch("DELETE FROM asked_path;")?;
    }

    for (path, (_, new_hash)) in best {
        if new_hash.is_some() {
            out.insert(path);
        }
    }
    Ok(out)
}

pub fn tree_at(conn: &Connection, changeset: &str) -> ZResult<Vec<(String, String)>> {
    Ok(tree_at_with_mode(conn, changeset)?
        .into_iter()
        .map(|(p, h, _)| (p, h))
        .collect())
}

/// The tree at a changeset, with the mode each file carried.
///
/// A mode is not content. A script marked executable and the same script without the bit are the same
/// bytes and different trees to git, and a reader that only sees paths and hashes cannot tell them
/// apart. `100644` is the default for a row written before the column existed, which is what those
/// rows are.
pub fn tree_at_with_mode(
    conn: &Connection,
    changeset: &str,
) -> ZResult<Vec<(String, String, String)>> {
    let reachable = tree_lineage(conn, changeset)?;
    if reachable.is_empty() {
        return Ok(Vec::new());
    }

    // Walk the reachable changesets newest first, taking the first row seen for
    // each path. The order is the distance from `changeset`, not the clock:
    // changesets made in one burst share a timestamp to the second, and ordering
    // by time then picks an arbitrary winner. That produced a wrong tree whenever
    // a path was deleted and later added back in the same second, which is what a
    // test caught.
    //
    // `ancestors_bfs` returns the id itself first, then its parents level by
    // level, so the index is the distance from the head.
    let rank: std::collections::HashMap<&str, usize> = reachable
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();

    // SQLite limits bound variables per statement. A long history can exceed that limit even though
    // each changeset id is valid, so read the reachable ids in chunks instead of constructing one
    // statement with one placeholder per ancestor.
    let variable_limit =
        conn.limit(rusqlite::limits::Limit::SQLITE_LIMIT_VARIABLE_NUMBER)? as usize;
    let chunk_size = variable_limit.max(1);
    let mut rows: Vec<(String, String, Option<String>, String)> = Vec::new();
    for ids in reachable.chunks(chunk_size) {
        let placeholders = in_placeholders(ids.len());
        let sql = format!(
            "SELECT cf.changeset_id, cf.path, cf.new_hash, COALESCE(cf.mode, '100644')
             FROM changeset_files cf WHERE cf.changeset_id IN ({})",
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> =
            ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let chunk_rows = stmt
            .query_map(params.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.extend(chunk_rows);
    }

    // Sort by distance **before** deciding, rather than trusting the order SQLite returns.
    //
    // The statement has no `ORDER BY` and cannot usefully have one: the ranking is a position in
    // `ancestors_bfs`'s output, not a column, so expressing it in SQL means a `CASE` with one branch per
    // reachable changeset - 97,399 of them on the Linux import. Sorting the rows here costs
    // `n log n` on the rows that actually exist, which is the same list either way.
    //
    // Grapheme order is the right comparison because the ranking is an integer, and it removes the
    // dependence the previous version had on SQLite returning rows newest-first. That dependence was
    // real and harmless only by luck: a mutant that let every row overwrite passed all 257 store tests
    // until a fixture inserted the newest row first (see
    // `the_newest_row_wins_even_when_the_query_returns_it_first`).
    rows.sort_by_key(|(cs, _, _, _)| rank.get(cs.as_str()).copied().unwrap_or(usize::MAX));

    // Nearest to the head wins. A null hash is a deletion, which also wins over
    // anything older for that path.
    let mut seen: std::collections::HashMap<String, (usize, Option<String>, String)> =
        std::collections::HashMap::new();
    for (cs, path, hash, mode) in rows {
        let d = match rank.get(cs.as_str()) {
            Some(d) => *d,
            None => continue,
        };
        match seen.get(&path) {
            Some((best, _, _)) if *best <= d => {}
            _ => {
                seen.insert(path, (d, hash, mode));
            }
        }
    }

    let mut files: Vec<(String, String, String)> = seen
        .into_iter()
        .filter_map(|(p, (_, h, m))| h.map(|hash| (p, hash, m)))
        .collect();
    files.sort();
    Ok(files)
}
