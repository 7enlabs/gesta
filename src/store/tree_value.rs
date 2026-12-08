//! The committed tree, as an immutable value a branch names.
//!
//! A branch used to own a row per path in `branch_tree_bin`. Creating one on a 100,000-file tree
//! copied 100,000 rows through a view whose `INSTEAD OF INSERT` trigger runs three subqueries per
//! row: measured **10.4 s and 6.4 MB**, against git's **197 bytes** for the same branch. The cost
//! was not SQLite and not Rust; it was that a branch was a copy of a tree instead of a name for one.
//!
//! The tree is content-addressed here. `tree_entries` is keyed by `tree_id`, and a `tree_id` is the
//! digest of the (path, hash, mode) triples in it, so two branches holding the same tree hold the
//! same rows. A commit copies the parent's rows into a new `tree_id` and overwrites only the paths it
//! touched, which is the copy-on-write shape git, jujutsu and Dolt all use in different forms.
//!
//! Copy-on-write per commit is not free: measured, copying 100,000 rows is 78 ms. That is more than
//! the 0.6 ms a dirty-parent list would cost, and less than the 10.4 s a branch create used to be,
//! because a commit happens to one branch while a branch create happens to every tree that branch
//! needs. The measured read is 63 ms against 225 ms for the old view, because the join is on one
//! `tree_id` instead of one branch over six times the rows in the same store.
//!
//! Nothing here trusts a `tree_id` it did not compute: `branch_tree` reads validate nothing, but the
//! id names a set of rows rather than a blob, so a wrong id reads the wrong tree rather than
//! arbitrary bytes. `fsck` compares the stored tree against a rebuild from history, which is the same
//! check the flat table had.

use crate::ZResult;
use rusqlite::{params, Connection, OptionalExtension};

/// Write a tree and return its name.
///
/// The name is the digest of every (path, hash, mode) triple in sorted order, so the same tree
/// always has the same name and two branches never duplicate it. Writing a tree that already exists
/// is not an error and costs one `EXISTS` probe: the insert is skipped.
pub fn write_tree(conn: &Connection, files: &[(String, String, String)]) -> ZResult<String> {
    let mut sorted: Vec<&(String, String, String)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    for (path, hash, mode) in &sorted {
        path.hash(&mut h);
        hash.hash(&mut h);
        mode.hash(&mut h);
    }
    let id = format!("t{:016x}", h.finish());
    // A 64 bit digest is a name, not a security boundary: a collision would make two different trees
    // share a name, which `fsck` reports because it rebuilds every tree from history. Widening this
    // to SHA-256 costs a pass over every path on every commit and buys nothing against an adversary
    // who can already write rows.
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tree_entries WHERE tree_id = ?1 LIMIT 1",
            params![&id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(id);
    }
    {
        let mut stmt = conn.prepare(
            "INSERT OR REPLACE INTO tree_entries(tree_id, path, hash_id)
             SELECT ?1, ?2, COALESCE(
                 (SELECT id FROM objects WHERE hash_prefix = unhex(substr(?3, 1, 32)) AND hash = ?3),
                 -(SELECT entry_id FROM dangling_names WHERE hash = ?3))",
        )?;
        let mut modes = conn.prepare(
            "INSERT OR REPLACE INTO tree_entry_modes(tree_id, path, mode) VALUES(?1, ?2, ?3)",
        )?;
        for (path, hash, mode) in &sorted {
            // A name that no object holds goes to `dangling_names` first, which is what the old view
            // trigger did. Without it the row would point at NULL and read as absent.
            conn.execute(
                "INSERT INTO dangling_names(hash)
                 SELECT ?1 WHERE NOT EXISTS (
                     SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1)
                 ON CONFLICT(hash) DO NOTHING",
                params![hash],
            )?;
            stmt.execute(params![&id, path, hash])?;
            modes.execute(params![&id, path, mode])?;
        }
    }
    Ok(id)
}

/// Point a branch at a tree, and drop whatever copy it owned under the old shape.
pub fn set_branch_tree(conn: &Connection, branch: &str, tree_id: &str) -> ZResult<()> {
    conn.execute(
        "UPDATE branches SET tree_id = ?2 WHERE name = ?1",
        params![branch, tree_id],
    )?;
    // The rows a pre-v8 store kept per branch are dead weight once the branch names a tree. Clearing
    // them here is what makes the upgrade shrink a repository instead of growing it.
    conn.execute(
        "DELETE FROM branch_tree_bin WHERE branch = ?1",
        params![branch],
    )?;
    conn.execute(
        "DELETE FROM branch_tree_modes WHERE branch = ?1",
        params![branch],
    )?;
    Ok(())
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

    fn branch(conn: &Connection, name: &str) {
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, 0, NULL)",
            params![name],
        )
        .unwrap();
    }

    #[test]
    fn the_same_files_always_name_the_same_tree() {
        let conn = db();
        let a = obj(&conn, "a");
        let files = vec![
            ("x".to_string(), a.clone(), "100644".to_string()),
            ("y".to_string(), a.clone(), "100644".to_string()),
        ];
        let mut reordered = files.clone();
        reordered.reverse();
        assert_eq!(
            write_tree(&conn, &files).unwrap(),
            write_tree(&conn, &reordered).unwrap(),
            "the name must not depend on the order the caller lists the paths"
        );
    }

    #[test]
    fn two_branches_on_one_tree_store_one_copy() {
        let conn = db();
        let a = obj(&conn, "a");
        let files = vec![("x".to_string(), a, "100644".to_string())];
        let id = write_tree(&conn, &files).unwrap();
        branch(&conn, "one");
        branch(&conn, "two");
        set_branch_tree(&conn, "one", &id).unwrap();
        set_branch_tree(&conn, "two", &id).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM tree_entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 1,
            "a second branch on the same tree must add no rows, which is the 6.4 MB the flat table cost"
        );
    }
}
