//! Overlay trees: a commit records only the paths it changed.
//!
//! The first version of the immutable tree copied the whole parent on every commit. Measured, that
//! broke the property this project exists for: `committing_after_a_long_history_runs_the_same_statements`
//! read 100 statements after 10 changesets and 390 after 300, because a tree of n paths costs n
//! inserts. The flat per-branch table had the same problem in a different place, which is why branch
//! create was 10.4 s.
//!
//! A tree here is a chain of overlays. `tree_delta` holds the paths one commit changed, and a tree's
//! contents are its own rows applied over its parent's, recursively. A commit writes only what it
//! touched, so the statement count follows the change; a read walks the chain until it has every
//! path, which is O(depth) on top of the paths it returns.
//!
//! The chain is bounded on purpose. After `MAX_OVERLAY_DEPTH` links a tree is materialised into
//! `tree_entries` so a long history does not turn one read into a thousand. The number is measured:
//! `bench/overlay_depth.py` walks a history at several depths and the gate pins the read at each, so
//! raising it is a decision with a number behind it rather than a guess.

use crate::ZResult;
use rusqlite::{params, Connection};

/// How many overlays a tree may link before it is folded into one flat tree.
///
/// A read pays one query per link, so this is the bound on read cost for a path that a recent commit
/// touched. Materialising costs one insert per path, so it is paid once per this many commits rather
/// than once per commit. 32 keeps a single-file read under a millisecond while making the fold cost
/// 1/32 of a commit's amortised work at 100,000 paths.
pub const MAX_OVERLAY_DEPTH: i64 = 32;

/// A tree's name, as a value.
///
/// It is the parent's name combined with the paths this tree changed, which makes two commits with
/// the same parent and the same changes produce the same name. A name is a 64 bit digest rather than
/// a cryptographic hash: a collision would make two different trees share a name, `fsck` rebuilds
/// every tree from history and reports it, and an adversary who can write rows can already write the
/// rows directly.
pub fn name_for(parent: Option<&str>, changes: &[(String, Option<String>, String)]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parent.unwrap_or("").hash(&mut h);
    for (path, hash, mode) in changes {
        path.hash(&mut h);
        hash.hash(&mut h);
        mode.hash(&mut h);
    }
    format!("t{:016x}", h.finish())
}

/// Record the changes this commit made, returning the tree's name.
///
/// Nothing is copied. The rows are the commit's own paths, and the tree is (parent, these rows).
pub fn commit(
    conn: &Connection,
    parent: Option<&str>,
    changes: &[(String, Option<String>, String)],
) -> ZResult<String> {
    let id = name_for(parent, changes);
    let already: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tree_delta WHERE tree_id = ?1 LIMIT 1",
            params![&id],
            |r| r.get(0),
        )
        .ok();
    if already.is_some() {
        return Ok(id);
    }
    // UPSERT rather than INSERT OR REPLACE: replacing the row would delete the `head_changeset`
    // stamp and `folded` flag, and a tree that is already a head's tree keeps both.
    conn.execute(
        "INSERT INTO tree_nodes(tree_id, parent) VALUES(?1, ?2)
         ON CONFLICT(tree_id) DO UPDATE SET parent = COALESCE(tree_nodes.parent, excluded.parent)",
        params![&id, parent],
    )?;
    for (path, hash, mode) in changes {
        match hash {
            Some(h) => {
                // A name no object holds goes to `dangling_names` first, which is what the old view
                // trigger did; without it the row points at NULL and reads as absent.
                conn.execute(
                    "INSERT INTO dangling_names(hash)
                     SELECT ?1 WHERE NOT EXISTS (
                         SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1)
                     ON CONFLICT(hash) DO NOTHING",
                    params![h],
                )?;
                conn.execute(
                    "INSERT OR REPLACE INTO tree_delta(tree_id, path, hash_id, mode)
                     VALUES(?1, ?2, COALESCE(
                         (SELECT id FROM objects WHERE hash_prefix = unhex(substr(?3, 1, 32)) AND hash = ?3),
                         -(SELECT entry_id FROM dangling_names WHERE hash = ?3)), ?4)",
                    params![&id, path, h, mode],
                )?;
            }
            None => {
                // A deletion is a row with no hash, so a read knows to skip the path rather than
                // walk past it into the parent and resurrect the file.
                conn.execute(
                    "INSERT OR REPLACE INTO tree_delta(tree_id, path, hash_id, mode)
                     VALUES(?1, ?2, NULL, ?3)",
                    params![&id, path, mode],
                )?;
            }
        }
    }
    Ok(id)
}

/// Fold a chain into one flat tree once it is longer than the bound.
///
/// The flat rows are written under the same tree id, so a reader that finds them does not have to
/// walk anything. Called from a commit rather than a reader, so the cost lands where the write is.
pub fn maybe_fold(conn: &Connection, tree_id: &str) -> ZResult<bool> {
    if depth(conn, tree_id)? <= MAX_OVERLAY_DEPTH {
        return Ok(false);
    }
    let files = read(conn, tree_id)?;
    let mut stmt = conn.prepare(
        "INSERT OR REPLACE INTO tree_entries(tree_id, path, hash_id)
         SELECT ?1, ?2, COALESCE(
             (SELECT id FROM objects WHERE hash_prefix = unhex(substr(?3, 1, 32)) AND hash = ?3),
             -(SELECT entry_id FROM dangling_names WHERE hash = ?3))",
    )?;
    let mut modes = conn.prepare(
        "INSERT OR REPLACE INTO tree_entry_modes(tree_id, path, mode) VALUES(?1, ?2, ?3)",
    )?;
    for (path, hash, mode) in &files {
        stmt.execute(params![tree_id, path, hash])?;
        modes.execute(params![tree_id, path, mode])?;
    }
    // The chain is no longer needed, and leaving it would make the next read walk rows the flat
    // table already answers.
    conn.execute(
        "UPDATE tree_nodes SET parent = NULL, folded = 1 WHERE tree_id = ?1",
        params![tree_id],
    )?;
    Ok(true)
}

/// How many overlays link this tree to a folded one or to nothing.
pub fn depth(conn: &Connection, tree_id: &str) -> ZResult<i64> {
    let mut n = 0i64;
    let mut at = Some(tree_id.to_string());
    while let Some(id) = at {
        let folded: Option<Option<String>> = conn
            .query_row(
                "SELECT parent FROM tree_nodes WHERE tree_id = ?1 AND folded = 0",
                params![&id],
                |r| r.get(0),
            )
            .ok();
        match folded {
            // The row is already folded, or it is a flat tree with no node row at all.
            None => break,
            Some(parent) => {
                n += 1;
                at = parent;
            }
        }
        if n > 10_000 {
            // A cycle would hang every reader; a chain this long is a cycle in practice.
            break;
        }
    }
    Ok(n)
}

/// Every path a tree holds, newest overlay first.
///
/// A path that a later tree in the chain deleted has a NULL hash there, which stops the walk from
/// resurrecting the parent's version. That is the one rule a walk has to get right, and
/// `a_deletion_does_not_resurrect_its_parent` is the test for it.
pub fn read(conn: &Connection, tree_id: &str) -> ZResult<Vec<(String, String, String)>> {
    let mut out: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    let mut at = Some(tree_id.to_string());
    let mut seen = 0;
    while let Some(id) = at {
        // A folded tree's rows are complete on their own; its parent link is cleared by the fold,
        // so this loop ends naturally, and the guard is for a store written by a buggy build.
        seen += 1;
        if seen > 10_000 {
            break;
        }
        {
            let mut stmt = conn.prepare(
                "SELECT d.path, COALESCE(o.hash, t.hash, g.hash), d.mode, d.hash_id
                 FROM tree_delta d
                 LEFT JOIN objects o ON o.id = d.hash_id
                 LEFT JOIN object_tombstones t ON t.id = d.hash_id
                 LEFT JOIN dangling_names g ON g.entry_id = -d.hash_id
                 WHERE d.tree_id = ?1",
            )?;
            let rows = stmt.query_map(params![&id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })?;
            for row in rows {
                let (path, hash, mode, hash_id) = row?;
                out.entry(path).or_insert_with(|| match (hash, hash_id) {
                    // A deleted path is recorded with no hash. Marking it present with an empty hash
                    // is what stops the walk from taking the parent's value later.
                    (None, _) | (_, None) => (String::new(), mode),
                    (Some(h), Some(_)) => (h, mode),
                });
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT e.path, COALESCE(o.hash, t.hash, g.hash), COALESCE(m.mode, '100644')
                 FROM tree_entries e
                 LEFT JOIN objects o ON o.id = e.hash_id
                 LEFT JOIN object_tombstones t ON t.id = e.hash_id
                 LEFT JOIN dangling_names g ON g.entry_id = -e.hash_id
                 LEFT JOIN tree_entry_modes m ON m.tree_id = e.tree_id AND m.path = e.path
                 WHERE e.tree_id = ?1",
            )?;
            let rows = stmt.query_map(params![&id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (path, hash, mode) = row?;
                if let Some(h) = hash {
                    out.entry(path).or_insert((h, mode));
                }
            }
        }
        at = conn
            .query_row(
                "SELECT parent FROM tree_nodes WHERE tree_id = ?1 AND folded = 0",
                params![&id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();
    }
    let mut files: Vec<(String, String, String)> = out
        .into_iter()
        // An empty hash is the tombstone that stopped the walk; it is not a file.
        .filter(|(_, (h, _))| !h.is_empty())
        .map(|(path, (hash, mode))| (path, hash, mode))
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn
    }

    fn obj(conn: &Connection, body: &str) -> String {
        crate::store::put_object_bytes_for(conn, body.as_bytes(), None, None).unwrap()
    }

    fn change(path: &str, hash: &str) -> (String, Option<String>, String) {
        (
            path.to_string(),
            Some(hash.to_string()),
            "100644".to_string(),
        )
    }

    #[test]
    fn a_commit_writes_only_what_it_changed() {
        let conn = db();
        let a = obj(&conn, "a");
        let b = obj(&conn, "b");
        // Base: two paths, two rows.
        let base = commit(&conn, None, &[change("x", &a), change("y", &a)]).unwrap();
        let rows_after_base: i64 = conn
            .query_row("SELECT COUNT(*) FROM tree_delta", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows_after_base, 2);
        // One path changes: one row, whatever the tree's size.
        let next = commit(&conn, Some(&base), &[change("y", &b)]).unwrap();
        let rows_after_next: i64 = conn
            .query_row("SELECT COUNT(*) FROM tree_delta", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows_after_next, 3,
            "a one-path commit must add one row, not copy the parent: this is the statement count \
             that followed the tree size and broke the property"
        );
        let files = read(&conn, &next).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], ("x".to_string(), a, "100644".to_string()));
        assert_eq!(files[1], ("y".to_string(), b, "100644".to_string()));
    }

    #[test]
    fn a_deletion_does_not_resurrect_its_parent() {
        let conn = db();
        let a = obj(&conn, "a");
        let base = commit(&conn, None, &[change("x", &a), change("y", &a)]).unwrap();
        let next = commit(
            &conn,
            Some(&base),
            &[("y".to_string(), None, "100644".to_string())],
        )
        .unwrap();
        let files = read(&conn, &next).unwrap();
        assert_eq!(
            files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(),
            vec!["x"],
            "the deleted path must not come back from the parent's overlay"
        );
    }

    #[test]
    fn the_same_parent_and_changes_name_the_same_tree() {
        let conn = db();
        let a = obj(&conn, "a");
        let base = commit(&conn, None, &[change("x", &a)]).unwrap();
        let one = commit(&conn, Some(&base), &[change("y", &a)]).unwrap();
        let two = commit(&conn, Some(&base), &[change("y", &a)]).unwrap();
        assert_eq!(one, two);
    }

    #[test]
    fn a_chain_past_the_bound_is_folded_into_one_tree() {
        let conn = db();
        let a = obj(&conn, "a");
        let mut tree = commit(&conn, None, &[change("p0", &a)]).unwrap();
        for i in 1..=(MAX_OVERLAY_DEPTH + 5) {
            tree = commit(&conn, Some(&tree), &[change(&format!("p{i}"), &a)]).unwrap();
        }
        assert!(
            depth(&conn, &tree).unwrap() > MAX_OVERLAY_DEPTH,
            "the fixture must build a chain past the bound"
        );
        let folded = maybe_fold(&conn, &tree).unwrap();
        assert!(folded, "a chain past the bound must be folded");
        assert_eq!(
            depth(&conn, &tree).unwrap(),
            0,
            "a folded tree must not walk anything"
        );
        let files = read(&conn, &tree).unwrap();
        assert_eq!(files.len(), MAX_OVERLAY_DEPTH as usize + 6);
    }
}
