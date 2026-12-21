use super::*;

pub fn integrity_problems(
    conn: &Connection,
    root: Option<&std::path::Path>,
) -> ZResult<Vec<String>> {
    use rusqlite::OptionalExtension;
    let mut out = Vec::new();

    // Every changeset_file must point at objects that exist.
    let refs: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT changeset_id, path, old_hash, new_hash FROM changeset_files ORDER BY changeset_id, path",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (cs, path, old, new) in &refs {
        for h in [old, new].into_iter().flatten() {
            if get_object_bytes(conn, h).is_err() {
                out.push(format!(
                    "MISSING object {} referenced by {} ({})",
                    h, cs, path
                ));
            }
        }
    }

    // Every stored object must hash to the name it is stored under (#335).
    //
    // `objects.hash` was trusted as an identifier and never re-derived, so replacing an object's
    // bytes left the row, the changeset, the signature and every reader untouched: `show`, `verify`,
    // `fsck` and `checkout` all reported success while serving altered content. A name in a
    // content-addressed store is supposed to *be* the hash of the content.
    //
    // Checked here rather than only in `fsck` because `verify-backup` calls this function to decide
    // whether a backup is usable, and a sealed backup carrying altered bytes was the other half of
    // the hole: the store propagated to another machine and verified there again.
    //
    // `get_object_bytes`, not a raw column read. It is the path every reader takes and it resolves
    // deltas, packed groups and compression; reading the column directly would test something other
    // than what `checkout` serves, and would report a delta object as corrupt because its stored body
    // is a set of line operations rather than the file.
    {
        let mut stmt = conn.prepare("SELECT hash FROM objects ORDER BY hash")?;
        let hashes: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for hash in hashes {
            match get_object_bytes(conn, &hash) {
                Ok(bytes) => {
                    let actual = hash_bytes(&bytes);
                    if actual != hash {
                        out.push(format!(
                            "CORRUPT object {} does not match its name (its content hashes to {})",
                            hash,
                            &actual[..actual.len().min(16)]
                        ));
                    }
                }
                Err(e) => out.push(format!("CORRUPT object {} cannot be read: {}", hash, e)),
            }
        }
    }

    // Every parent must exist, except at a shallow boundary.
    let boundaries: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("SELECT changeset_id FROM shallow_roots")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?
    };
    let parents: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT id, parent, parent2 FROM changesets")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, p1, p2) in &parents {
        for p in [p1, p2].into_iter().flatten() {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM changesets WHERE id = ?1",
                    rusqlite::params![p],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() && !boundaries.contains(id) {
                out.push(format!("MISSING parent {} referenced by {}", p, id));
            }
        }
    }

    // Every branch head must exist.
    let branches: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT name, head FROM branches")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, head) in &branches {
        if let Some(h) = head {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM changesets WHERE id = ?1",
                    rusqlite::params![h],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                out.push(format!(
                    "MISSING changeset {} is the head of branch {}",
                    h, name
                ));
            }
        }
    }

    // A sidecar object's file must be beside the database. Without a root there is no place to look,
    // and a backup file holds every object inside itself, so the check is skipped rather than passed.
    if let Some(root) = root {
        let outside: Vec<String> = {
            let mut stmt = conn.prepare("SELECT hash FROM objects WHERE sidecar = 1")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let gone: Vec<&String> = outside
            .iter()
            .filter(|h| !sidecar::holds(root, h))
            .collect();
        if !gone.is_empty() {
            out.push(format!(
                "MISSING {} of {} sidecar object(s) have no file beside the database",
                gone.len(),
                outside.len()
            ));
        }
    }

    // The maintained tree must equal a rebuild from history.
    let with_heads: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT name, head FROM branches WHERE head IS NOT NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, head) in &with_heads {
        let mut expected = tree_at(conn, head)?;
        let mut stored: Vec<(String, String)> = {
            let mut stmt =
                conn.prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1 ORDER BY path")?;
            let rows = stmt.query_map(rusqlite::params![name], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        stored.sort();
        expected.sort();
        if stored != expected {
            let missing = expected.iter().filter(|e| !stored.contains(e)).count();
            let extra = stored.iter().filter(|s| !expected.contains(s)).count();
            out.push(format!(
                "STALE tree for branch {}: {} row(s) stored, {} in history ({} missing, {} extra)",
                name,
                stored.len(),
                expected.len(),
                missing,
                extra
            ));
        }
    }
    // The operation log's own bookkeeping, which nothing checked before.
    //
    // Two ways it goes wrong after a prune, both silent:
    //
    // - `parent_op` naming a row that `ops::prune` deleted. The chain is what `undo` walks back
    //   through, so a dangling parent reads as an operation whose predecessor vanished: undo either
    //   stops early or restores the wrong snapshot, and neither raises an error.
    // - `repo_state.ops.floor` that is missing, unparsable, or above the oldest surviving row. The
    //   floor is what tells a reader where the log starts; a floor past the data claims operations
    //   are gone that are sitting right there, and `gesta ops` would refuse to print them.
    let dangling: i64 = conn.query_row(
        "SELECT COUNT(*) FROM operations o
         WHERE o.parent_op IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM operations p WHERE p.id = o.parent_op)",
        [],
        |r| r.get(0),
    )?;
    if dangling > 0 {
        out.push(format!(
            "BROKEN operation log: {} parent_op pointer(s) name a row that is not there",
            dangling
        ));
    }

    if let Some(floor) = conn
        .query_row(
            "SELECT value FROM repo_state WHERE key = 'ops.floor'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        match floor.parse::<i64>() {
            Ok(n) if n < 0 => {
                out.push(format!("BROKEN operation log: ops.floor is negative ({n})"));
            }
            Ok(n) => {
                let oldest: Option<i64> =
                    conn.query_row("SELECT MIN(id) FROM operations", [], |r| r.get(0))?;
                if let Some(oldest) = oldest {
                    if n >= oldest {
                        out.push(format!(
                            "BROKEN operation log: ops.floor is {} but the oldest operation still \
                             stored is {}",
                            n, oldest
                        ));
                    }
                }
            }
            Err(_) => {
                out.push(format!(
                    "BROKEN operation log: ops.floor is {:?}, which is not a number",
                    floor
                ));
            }
        }
    }

    Ok(out)
}
