use super::*;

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
    let reachable = ancestors_bfs(conn, changeset)?;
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

    let placeholders = in_placeholders(reachable.len());
    let sql = format!(
        "SELECT cf.changeset_id, cf.path, cf.new_hash, COALESCE(cf.mode, '100644')
         FROM changeset_files cf WHERE cf.changeset_id IN ({})",
        placeholders
    );
    let mut stmt = conn.prepare(&sql)?;
    let params: Vec<&dyn rusqlite::ToSql> = reachable
        .iter()
        .map(|s| s as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt
        .query_map(params.as_slice(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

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
