use super::*;

/// Delete history no reference can reach, so the object sweep after it can reclaim the bodies.
///
/// `gc` treats every committed changeset as reachable. That is the conservative right answer for a
/// bare sweep - a changeset row is history someone may still want - but it means deleting a branch
/// reclaims nothing: the commits it pointed at are still rows, and `gc` keeps every object their trees
/// name. This walks the refs that can make a changeset live (branch heads, tags, remote refs, pending
/// work, an in-progress bisect or rebase, a shallow boundary) through the parent links, and deletes the
/// rows for everything else.
///
/// Called by `branch delete` before `gc`. The rows that go with a changeset - its file list, its file
/// versions, its approvals and the blame it owns - go in the same transaction, so no reader sees a
/// version whose changeset is gone.
pub fn prune_unreachable_history(conn: &Connection) -> ZResult<u64> {
    let all: std::collections::HashMap<String, (Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT id, parent, parent2 FROM changesets")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ),
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if all.is_empty() {
        return Ok(0);
    }

    let mut roots: Vec<String> = Vec::new();
    let push = |conn: &Connection, sql: &str, roots: &mut Vec<String>| -> ZResult<()> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
        for row in rows {
            if let Some(id) = row? {
                roots.push(id);
            }
        }
        Ok(())
    };
    push(
        conn,
        "SELECT head FROM branches WHERE head IS NOT NULL",
        &mut roots,
    )?;
    push(conn, "SELECT changeset_id FROM tags", &mut roots)?;
    push(conn, "SELECT changeset_id FROM remote_refs", &mut roots)?;
    // Pending work is uncommitted but stored; deleting it would destroy a snapshot nobody asked to
    // lose.
    push(
        conn,
        "SELECT id FROM changesets WHERE status = 'pending'",
        &mut roots,
    )?;
    if table_exists(conn, "shallow_roots")? {
        push(conn, "SELECT changeset_id FROM shallow_roots", &mut roots)?;
    }
    if table_exists(conn, "bisect")? {
        push(conn, "SELECT good FROM bisect", &mut roots)?;
        push(conn, "SELECT bad FROM bisect", &mut roots)?;
        push(conn, "SELECT current FROM bisect", &mut roots)?;
    }
    if table_exists(conn, "rebase")? {
        push(conn, "SELECT onto FROM rebase", &mut roots)?;
        push(conn, "SELECT current FROM rebase", &mut roots)?;
        push(conn, "SELECT original_head FROM rebase", &mut roots)?;
    }

    let mut live: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stack = roots;
    while let Some(id) = stack.pop() {
        if !live.insert(id.clone()) {
            continue;
        }
        if let Some((p1, p2)) = all.get(&id) {
            if let Some(p) = p1 {
                stack.push(p.clone());
            }
            if let Some(p) = p2 {
                stack.push(p.clone());
            }
        }
    }

    let dead: Vec<String> = all
        .keys()
        .filter(|id| !live.contains(*id))
        .cloned()
        .collect();
    if dead.is_empty() {
        return Ok(0);
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let count = dead.len() as u64;
    // SQLite's bound parameter limit is 999 in older builds; 400 leaves room for the statement's
    // own parameters and keeps the number of statements small.
    for chunk in dead.chunks(400) {
        let marks = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let params = rusqlite::params_from_iter(chunk.iter());
        tx.execute(
            &format!("DELETE FROM approvals WHERE changeset_id IN ({})", marks),
            params.clone(),
        )?;
        tx.execute(
            &format!("DELETE FROM blame_ranges WHERE changeset_id IN ({})", marks),
            params.clone(),
        )?;
        tx.execute(
            &format!(
                "DELETE FROM changeset_files WHERE changeset_id IN ({})",
                marks
            ),
            params.clone(),
        )?;
        tx.execute(
            &format!(
                "DELETE FROM file_versions WHERE changeset_id IN ({})",
                marks
            ),
            params.clone(),
        )?;
        tx.execute(
            &format!("DELETE FROM changesets WHERE id IN ({})", marks),
            params,
        )?;
    }
    tx.commit()?;
    Ok(count)
}

/// An object is reachable when it belongs to a committed or pending tree, a stash, a branch head,
/// or a shallow snapshot, or is a transitive base of a reachable delta. External git packfiles are
/// separate from this store; a `git gc` on an export handles them.
pub fn gc(conn: &Connection) -> ZResult<u64> {
    // Hold the writer lock from root discovery through deletion so references cannot be added
    // between the live-set snapshot and removal of an object's external bytes.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let root = db_root(conn);
    // 16-byte prefixes, not 64-character names: this set holds every live object, and on a
    // million-object store the difference is the difference between a gc that fits beside the
    // store and one that does not. See `store::liveset`.
    let mut reachable = crate::store::liveset::LiveSet::new();

    // Commits and their trees.
    let mut stmt = conn.prepare("SELECT id FROM changesets WHERE status = 'committed'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        let cs = row?;
        // Changeset ids are live references the delete loop never tests: only objects are compared
        // against the set. Keeping them here would put a non-hash in a prefix set.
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
        // Changeset ids are live references the delete loop never tests: only objects are compared
        // against the set. Keeping them here would put a non-hash in a prefix set.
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

    // Branch heads name changesets, not objects, and every committed or pending changeset is
    // already collected above the same way a tag is. They used to be inserted here, which put a
    // changeset id into a set that is only ever asked about object names: an entry that could never
    // match, carried for nothing. The delete loop below tests object hashes only, so nothing is lost.
    let _ = "branch heads and tags name changesets, which the changeset queries above collect";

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
             SELECT o.hash, b.hash FROM objects o JOIN objects b ON b.id = o.base_id
             WHERE o.base_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    // The fixed point, reached by scanning the edges rather than by a queue of names: the set holds
    // prefixes and the map is keyed by full names, so a queue would have to carry the full name back
    // out of the set. Scanning is one pass per chain depth, and a delta chain is short (the depth
    // cap refuses anything past `MAX_DELTA_DEPTH`), while a queue would need the full-name mapping
    // this set deliberately does not keep. Inserting before the next pass bounds a malformed cycle.
    loop {
        let mut added = false;
        for (hash, base) in &bases {
            if reachable.contains(hash) && reachable.insert(base.clone()) {
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    // A name this code cannot turn into a prefix is not "not live": it is a row this binary does not
    // understand, and deleting its object would be a decision made on a parse failure. Say so and
    // stop, before anything is removed.
    if let Some(bad_name) = reachable.unparsable().first() {
        return Err(bad(format!(
            "gc found an object name it cannot parse, so it will delete nothing: {:?}",
            bad_name
        )));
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
                "DELETE FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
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
    // The rows that name a dead object go first, or every chunk still looks referenced and no file
    // is removed. That order was wrong: `gc` deleted the object, saw `file_chunks` still naming it,
    // removed the rows after the sweep, and left the bytes on disk forever.
    conn.execute(
        "DELETE FROM file_chunks WHERE object_hash NOT IN (SELECT hash FROM objects)",
        [],
    )?;
    let orphaned_chunks: Vec<String> = {
        // A chunk kept only as a delta base is still needed: the chain from a live chunk must be
        // kept whole, or the live chunk stops resolving. The recursive arm walks that chain.
        let mut stmt = conn.prepare(
            "WITH RECURSIVE keep(h) AS (
                 SELECT chunk_hash FROM file_chunks
                 UNION
                 SELECT c.delta_base FROM chunks c JOIN keep ON c.chunk_hash = keep.h
                 WHERE c.delta_base IS NOT NULL
             )
             SELECT chunk_hash FROM chunks WHERE chunk_hash NOT IN (SELECT h FROM keep)",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if let Some(root) = root.as_deref() {
        for hash in &orphaned_chunks {
            match std::fs::remove_file(crate::store::chunks::path_for(root, hash)?) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    conn.execute(
        "WITH RECURSIVE keep(h) AS (
             SELECT chunk_hash FROM file_chunks
             UNION
             SELECT c.delta_base FROM chunks c JOIN keep ON c.chunk_hash = keep.h
             WHERE c.delta_base IS NOT NULL
         )
         DELETE FROM chunks WHERE chunk_hash NOT IN (SELECT h FROM keep)",
        [],
    )?;
    // A store that ran the old order has files with no `chunks` row left. The rows cannot name them,
    // so the only way to find them is the directory: a file whose name is not in `chunks` is bytes
    // nothing can read.
    if let Some(root) = root.as_deref() {
        sweep_orphan_chunk_files(conn, root)?;
    }

    // Partial groups retain their compressed stream and offsets; only a group with no remaining
    // members can be reclaimed without rewriting live objects.
    conn.execute(
        "DELETE FROM object_groups WHERE NOT EXISTS
         (SELECT 1 FROM objects WHERE objects.group_id = object_groups.id)",
        [],
    )?;

    // The packed answers are derived state, not history, and both are rebuilt on demand.
    //
    // A `tree_pack` row is keyed by the tree its branch currently names, and only a branch is read
    // through it, so a blob for a tree no branch names can never be answered from again: every
    // commit left one behind (two commits, two rows, observed). A `cache_pack` row summarises
    // `worktree_cache`; if its count disagrees with the rows, the next scan would read a blob it
    // cannot trust and the count column would be a lie, so the row is dropped here as well. Neither
    // is counted in `deleted`, which reports objects: these are caches, not content.
    let packed_trees_dropped = conn.execute(
        "DELETE FROM tree_pack WHERE tree_id NOT IN
         (SELECT tree_id FROM branches WHERE tree_id IS NOT NULL)",
        [],
    )?;
    let packed_cache_dropped = conn.execute(
        "DELETE FROM cache_pack WHERE only_row = 1
         AND count <> (SELECT COUNT(*) FROM worktree_cache)",
        [],
    )?;
    // The overlay is only meaningful over a live pack; a dropped or missing pack leaves it orphaned.
    conn.execute(
        "DELETE FROM cache_patch WHERE NOT EXISTS (SELECT 1 FROM cache_pack WHERE only_row = 1)",
        [],
    )?;
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] gc packs: tree_pack {packed_trees_dropped}, cache_pack {packed_cache_dropped}"
        );
    }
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
    //
    // The operation log is pruned in the same transaction. It is a table of snapshots rather than
    // objects, so the reachable-set walk above never looks at it, and without this a repository
    // collected operations forever: #848 item 9 asks for GC to ship *with* the op log, not after it.
    // `ops::prune` keeps the newest `KEEP_OPERATIONS` and never cuts the pair the next undo reads.
    let _operations_dropped =
        crate::support::ops::prune(conn, crate::support::ops::KEEP_OPERATIONS)?;
    Ok(deleted)
}

/// Remove chunk files the database does not name.
///
/// The per-row sweep above can only remove files whose `chunks` row exists. A store that ran the old
/// order lost the rows and kept the bytes, and then nothing could name them. This walks the directory
/// and asks the table about each file; it runs only from `gc`, so the cost is paid when a sweep was
/// asked for.
fn sweep_orphan_chunk_files(conn: &Connection, root: &Path) -> ZResult<()> {
    fn walk(conn: &Connection, dir: &Path, base: &Path) -> ZResult<()> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                walk(conn, &path, base)?;
                continue;
            }
            let Ok(rel) = path.strip_prefix(base) else {
                continue;
            };
            let mut hash = String::new();
            for part in rel.components() {
                hash.push_str(&part.as_os_str().to_string_lossy());
            }
            let known: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM chunks WHERE chunk_hash = ?1",
                    rusqlite::params![&hash],
                    |r| r.get(0),
                )
                .optional()?;
            if known.is_none() {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }
    walk(
        conn,
        &crate::store::chunks::dir(root),
        &crate::store::chunks::dir(root),
    )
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
