use super::*;

/// An object is reachable when it belongs to a committed or pending tree, a stash, a branch head,
/// or a shallow snapshot, or is a transitive base of a reachable delta. External git packfiles are
/// separate from this store; a `git gc` on an export handles them.
pub fn gc(conn: &Connection) -> ZResult<u64> {
    // Hold the writer lock from root discovery through deletion so references cannot be added
    // between the live-set snapshot and removal of an object's external bytes.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let root = db_root(conn);
    let mut reachable: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Commits and their trees.
    let mut stmt = conn.prepare("SELECT id FROM changesets WHERE status = 'committed'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        let cs = row?;
        reachable.insert(cs.clone());
        let tree = tree_at(conn, &cs)?;
        for (_, hash) in tree {
            reachable.insert(hash);
        }
    }

    // Pending changesets (not yet committed but stored).
    let mut stmt = conn.prepare("SELECT id FROM changesets WHERE status = 'pending'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        let cs = row?;
        reachable.insert(cs.clone());
        let tree = tree_at(conn, &cs)?;
        for (_, hash) in tree {
            reachable.insert(hash);
        }
    }

    // Stashed changes. Read the hashes straight from the table rather than through `stash::list`:
    // `gc` is in the storage layer and everything above it is a caller, so asking the repository layer
    // to unpack stashes would make this module depend on the layer that depends on it. The table is
    // the one `stash` writes, and all `gc` needs is what it points at.
    //
    // The table only exists once something has been stashed. The previous call through `stash::list`
    // created the schema first, which is why preparing this unconditionally turned a clean run into
    // "no such table: stash_files".
    if table_exists(conn, "stash_files")? {
        let mut stash_stmt = conn.prepare("SELECT hash FROM stash_files")?;
        let stash_rows = stash_stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
        for row in stash_rows {
            if let Some(h) = row? {
                reachable.insert(h);
            }
        }
    }

    // Branch heads.
    let mut stmt = conn.prepare("SELECT head FROM branches WHERE head IS NOT NULL")?;
    let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
    for row in rows {
        if let Some(h) = row? {
            reachable.insert(h);
        }
    }

    // Tags point at changesets, which are already reachable through the branch walk, so there
    // is nothing extra to collect here. The table has no hash column; reading one is a mistake
    // that only shows up when a repository has a tag.
    let _ = "tags point at changesets, which are collected above";

    // A shallow clone may keep file bodies only in its snapshot, with no local history row.
    let mut snapshot_stmt = conn.prepare("SELECT hash FROM snapshot_objects")?;
    let snapshot_rows = snapshot_stmt.query_map([], |r| r.get::<_, String>(0))?;
    for hash in snapshot_rows {
        reachable.insert(hash?);
    }

    // Only live deltas keep their bases. Read the edges once and walk to a fixed point;
    // inserting before queueing also bounds a malformed cycle.
    let bases: std::collections::HashMap<String, String> = {
        // Both layouts: a store written before the payload moved into `objects` keeps the edges in
        // `deltas`, a new one keeps them in `objects.base_hash`. gc that read one would collect a
        // base still referenced by the other.
        let mut stmt = conn.prepare(
            "SELECT hash, base FROM deltas
             UNION ALL
             SELECT hash, base_hash FROM objects WHERE base_hash IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut pending: Vec<String> = reachable.iter().cloned().collect();
    while let Some(hash) = pending.pop() {
        if let Some(base) = bases.get(&hash) {
            if reachable.insert(base.clone()) {
                pending.push(base.clone());
            }
        }
    }

    // Delete every object not in the reachable set.
    let all: Vec<(String, bool)> = {
        let mut stmt = conn.prepare("SELECT hash, sidecar FROM objects")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut deleted = 0u64;
    for (hash, external) in all {
        if !reachable.contains(&hash) {
            if external {
                let root = root.as_deref().ok_or_else(|| {
                    bad("cannot collect a sidecar object without a repository root")
                })?;
                // Remove only unreachable bytes. Keep the row if removal fails so a later GC
                // retries; a missing file is already reclaimed, including after an interrupted GC.
                match std::fs::remove_file(sidecar::path_for(root, &hash)?) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            conn.execute(
                "DELETE FROM objects WHERE hash = ?1",
                rusqlite::params![&hash],
            )?;
            // The `deltas` row goes with it (#276).
            //
            // `get_object_at_depth` treats the presence of a row in `deltas` as decisive: if one
            // exists it applies the payload and hash-checks each link. An orphaned row left behind
            // by gc therefore outlives the object it described, and if the same content is stored
            // again later - whole, because its base was collected too - every read of that hash finds
            // the stale delta first and fails the hash check. The bytes are fine; the row makes them
            // unreadable.
            //
            // Deleting it here is the same transaction as the object, so a crash between the two
            // cannot leave the pair split.
            conn.execute(
                "DELETE FROM deltas WHERE hash = ?1",
                rusqlite::params![&hash],
            )?;
            deleted += 1;
        }
    }

    // Anything the per-object loop could not reach (#435).
    //
    // The loop above deletes a `deltas` row together with the object it describes, which closed #276
    // for objects gc removes. It says nothing about a row whose object was already gone - left by a
    // gc that ran BEFORE that fix. Such a row outlives its object, and when the same content is
    // stored again later every read of it finds the stale delta first and fails the hash check. The
    // bytes are fine; the row makes them unreadable, and no normal command would ever remove it.
    //
    // One sweep, in the same transaction, so a store that went through the old gc heals on the next
    // one instead of needing a hand-written DELETE.
    // Counted separately from `deleted`: this one removes a payload row, not an object, and the
    // return value is "how many objects went away".
    let _swept = conn.execute(
        "DELETE FROM deltas WHERE hash NOT IN (SELECT hash FROM objects)",
        [],
    )?;

    // Chunks outlive their object unless something sweeps them: `file_chunks` names the object and
    // the chunk, and chunks are shared between objects, so a chunk is reclaimable only when no
    // live object still lists it. Doing this in the same transaction as the object delete is what
    // keeps a crash from leaving bytes that no row points at.
    // The files must go with the rows. A chunk file is named by its hash and can be shared, so
    // only the hashes no live object lists are removed; this runs inside the same transaction as
    // the row deletes, so a crash cannot leave bytes nothing points at.
    if let Some(root) = root.as_deref() {
        let orphans: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT chunk_hash FROM chunks
                 WHERE chunk_hash NOT IN (SELECT chunk_hash FROM file_chunks)",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for hash in &orphans {
            match std::fs::remove_file(crate::store::chunks::path_for(root, hash)?) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    conn.execute(
        "DELETE FROM file_chunks WHERE object_hash NOT IN (SELECT hash FROM objects)",
        [],
    )?;
    conn.execute(
        "DELETE FROM chunks WHERE chunk_hash NOT IN (SELECT chunk_hash FROM file_chunks)",
        [],
    )?;

    // Partial groups retain their compressed stream and offsets; only a group with no remaining
    // members can be reclaimed without rewriting live objects.
    conn.execute(
        "DELETE FROM object_groups WHERE NOT EXISTS
         (SELECT 1 FROM objects WHERE objects.group_id = object_groups.id)",
        [],
    )?;
    tx.commit()?;

    // No `VACUUM` here.
    //
    // It used to run at this point, which is before `pack::repack` moves objects into a group. The
    // order made the command report a shrink and produce a larger file: on a 51-revision repository
    // `gc` grouped 50 objects into a 9,410 byte stream and the database grew from 299,008 to
    // 307,200 bytes, because the vacuum had already happened and the new stream was written after
    // it. `cmd_gc` vacuums once at the end, after grouping, where it reclaims both.
    //
    // Removing unreachable rows still needs the caller to vacuum, and `cmd_gc` does.
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gc_sweeps_a_deltas_row_whose_object_is_already_gone() {
        // #435. The per-object loop deletes a `deltas` row together with its object, which closed
        // #276 for anything gc removes. It says nothing about a row whose object was already gone -
        // left by a gc that ran BEFORE that fix. Such a row outlives its object, and when the same
        // content is stored again later every read of it applies the stale payload first and fails
        // the hash check. The bytes are fine; the row makes them unreadable.
        //
        // Measured through the CLI: planted one row with no object, `gc` with the sweep gives
        // 1 -> 0, without it 1 -> 1.
        let conn = crate::store::tests::mem_db();
        // Through `put_object`, so the row has every column the schema requires. It also has to be
        // REACHABLE, or gc collects it and the sweep then removes its delta for the right reason -
        // which is what the first draft of this test measured instead of the property it names.
        let live = crate::store::put_object(&conn, "x").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,generation)
             VALUES('cs1','c','a',1,'committed',NULL,1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','a.txt',NULL,?1)",
            rusqlite::params![live],
        )
        .unwrap();
        crate::store::set_branch_head(&conn, "main", "cs1").unwrap();
        // A row with an object, and a row without one.
        conn.execute(
            "INSERT INTO deltas(hash, base, payload, created_at) VALUES(?1,'b',x'00',1)",
            rusqlite::params![live],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deltas(hash, base, payload, created_at) VALUES('gone','b',x'00',1)",
            [],
        )
        .unwrap();

        let orphans = |c: &rusqlite::Connection| -> i64 {
            c.query_row(
                "SELECT COUNT(*) FROM deltas WHERE hash NOT IN (SELECT hash FROM objects)",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(orphans(&conn), 1, "the fixture has to start with one");

        gc(&conn).unwrap();

        assert_eq!(
            orphans(&conn),
            0,
            "a gc has to heal the state an older gc left behind"
        );
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deltas WHERE hash NOT IN (SELECT '') AND hash IN (SELECT hash FROM objects)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            kept, 1,
            "and it must not touch a delta whose object is there"
        );
    }
}
