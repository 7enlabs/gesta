use super::*;

/// Branch head, or `None` for an empty branch.
pub fn branch_head(conn: &Connection, branch: &str) -> ZResult<Option<String>> {
    conn.query_row("SELECT head FROM branches WHERE name = ?1", params![branch], |r| {
        r.get::<_, Option<String>>(0)
    })
    .optional()?
    .ok_or_else(|| {
        // Name what exists, so a typo reads as a typo. A message that only says what is
        // missing leaves the reader unsure whether the branch was never made.
        let known: Vec<String> = conn
            .prepare("SELECT name FROM branches ORDER BY name LIMIT 8")
            .and_then(|mut s| {
                let rows = s.query_map([], |r| r.get::<_, String>(0))?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default();
        // The code travels with the message, so a caller can branch on "no such branch" without
        // matching the sentence. The sentence stays as it was: it names what exists and the fix.
        if known.is_empty() {
            Box::new(crate::support::error::Error::not_found(format!(
                "no such branch: {}; there are no branches yet, create one with `gesta branch create <name>`",
                branch
            ))) as Box<dyn std::error::Error>
        } else {
            Box::new(crate::support::error::Error::not_found(format!(
                "no such branch: {}; known branches: {}",
                branch,
                known.join(", ")
            ))) as Box<dyn std::error::Error>
        }
    })
}

// id allocation.

/// Allocate the next changeset sequence number atomically.
///
/// A read-then-write counter races: two concurrent agents both read N, both
/// write N+1 and then hash the same inputs, so one insert hits the primary key.
/// The increment has to happen inside SQLite itself, which is what RETURNING
/// gives us here.
pub fn next_changeset_seq(conn: &Connection) -> ZResult<u64> {
    let v: i64 = conn.query_row(
        "INSERT INTO repo_state(key, value) VALUES('changeset_seq', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
         RETURNING CAST(value AS INTEGER)",
        [],
        |r| r.get(0),
    )?;
    Ok(v.max(1) as u64)
}

/// Allocate a changeset id that is not already taken.
///
/// The id mixes a persisted monotonic sequence with message, author and
/// timestamp. Without the sequence, two agents writing the same message in the
/// same second would produce the same id and the second insert would be lost.
pub fn new_changeset_id(conn: &Connection, message: &str, author: &str) -> ZResult<String> {
    let seq = next_changeset_seq(conn)?;
    for attempt in 0..16u32 {
        let seed = format!("{}|{}|{}|{}|{}", message, author, now(), seq, attempt);
        let id = format!("cs{}", &hash_content(&seed)[..12]);
        let taken: Option<String> = conn
            .query_row(
                "SELECT id FROM changesets WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        if taken.is_none() {
            return Ok(id);
        }
    }
    Err(bad(
        "could not allocate a unique changeset id after 16 attempts",
    ))
}

/// Point a branch at `changeset` and keep the committed tree in step.
///
/// Every path that moves a head goes through here. `branch_tree` is derived data,
/// so a writer that forgets to update it makes `status` report files that are
/// already committed. One function is the only way to be sure there is no such
/// writer.
pub fn set_branch_head(conn: &Connection, branch: &str, changeset: &str) -> ZResult<()> {
    // The tree is updated from the changeset's own file list, not rebuilt.
    // Rebuilding reads every path in history, so committing one file cost the
    // size of the repository: 24 ms in a 500 file repository, 67 ms in an 8000
    // file one. Applying only what the changeset touched makes the cost follow
    // the size of the change: the same one file commit now measures 28.7 ms at
    // 500 files and 54.3 ms at 8000, which is 1.89x for a repository 16 times
    // larger (bench/scale.py, median of three rounds, spread 5 to 12 percent).
    //
    // The common case is a head that moves forward onto a commit whose parent is
    // the old head. Anything else (a merge, an undo, a remote apply) is not
    // incremental and falls back to a rebuild, which is correct and rare.
    // The head move and the tree update are one write (#96). A crash between them leaves the head on
    // a commit whose files are not in `branch_tree`, so `status` reports committed files as new and
    // `fsck` is clean because it never compares the two. The doc comment above says one function is
    // the only way to be sure there is no writer that forgets the tree; that guarantee needs the two
    // statements to land together or not at all.
    // SAVEPOINT, not BEGIN (#96). Half the callers pass a bare connection and half pass a
    // transaction they already opened (repo/mod.rs does), and a second BEGIN under an open
    // transaction is an error, not a nested transaction. A savepoint nests in both cases.
    conn.execute_batch("SAVEPOINT set_branch_head")?;
    let outcome = set_branch_head_inner(conn, branch, changeset);
    match outcome {
        Ok(()) => {
            conn.execute_batch("RELEASE set_branch_head")?;
            Ok(())
        }
        Err(e) => {
            // Put the branch back exactly as it was, tree included.
            let _ = conn.execute_batch("ROLLBACK TO set_branch_head");
            let _ = conn.execute_batch("RELEASE set_branch_head");
            Err(e)
        }
    }
}

fn set_branch_head_inner(conn: &Connection, branch: &str, changeset: &str) -> ZResult<()> {
    let old_head = branch_head(conn, branch)?;
    let parent = conn
        .query_row(
            "SELECT parent FROM changesets WHERE id = ?1",
            params![changeset],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();

    conn.execute(
        "UPDATE branches SET head = ?1 WHERE name = ?2",
        params![changeset, branch],
    )?;

    // A commit whose parent is the old head is a forward step and can be applied.
    // The caller may have re-parented the changeset onto the head just before
    // calling this, which is the same thing and still a forward step: what matters
    // is that the parent chain contains no other parent, since a merge has two.
    let parent2 = conn
        .query_row(
            "SELECT parent2 FROM changesets WHERE id = ?1",
            params![changeset],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let parent_matches = match (&old_head, &parent) {
        (Some(old), Some(p)) => old == p,
        // The first commit on an empty branch has no parent and no old head.
        (None, None) => true,
        _ => false,
    };
    let incremental = parent_matches && parent2.is_none();
    if incremental {
        apply_changeset_to_tree(conn, branch, changeset)?;
    } else {
        refresh_branch_tree(conn, branch)?;
    }
    Ok(())
}

/// Apply one changeset's file list to a branch's tree.
///
/// A path the changeset set to a hash replaces the row; a path it set to no hash
/// is a deletion and its row goes. Nothing else in the tree is read, which is what
/// keeps a commit proportional to the change.
fn apply_changeset_to_tree(conn: &Connection, branch: &str, changeset: &str) -> ZResult<()> {
    let files: Vec<(String, Option<String>, String)> = {
        let mut stmt = conn.prepare(
            "SELECT path, new_hash, COALESCE(mode, '100644') FROM changeset_files WHERE changeset_id = ?1",
        )?;
        let rows = stmt.query_map(params![changeset], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut put =
        conn.prepare("INSERT OR REPLACE INTO branch_tree(branch, path, hash) VALUES(?1, ?2, ?3)")?;
    let mut put_mode = conn.prepare(
        "INSERT OR REPLACE INTO branch_tree_modes(branch, path, mode) VALUES(?1, ?2, ?3)",
    )?;
    let mut del = conn.prepare("DELETE FROM branch_tree WHERE branch = ?1 AND path = ?2")?;
    let mut del_mode =
        conn.prepare("DELETE FROM branch_tree_modes WHERE branch = ?1 AND path = ?2")?;
    for (path, hash, mode) in files {
        match hash {
            Some(h) => {
                put.execute(params![branch, &path, h])?;
                put_mode.execute(params![branch, &path, mode])?;
            }
            None => {
                del.execute(params![branch, &path])?;
                del_mode.execute(params![branch, &path])?;
            }
        };
    }
    Ok(())
}

/// Move a branch back to having no head, and drop its tree.
pub fn clear_branch_head(conn: &Connection, branch: &str) -> ZResult<()> {
    // The head and its derived tree are cleared together or not at all (#309).
    //
    // `set_branch_head` was given a savepoint for exactly this reason (#96) and this sibling was
    // missed. A crash or an error between the two statements left `head` NULL with the old tree still
    // in place. The next commit on that branch read `old_head = None`, so the new changeset's parent
    // was NULL, `set_branch_head` took the incremental path, and `apply_changeset_to_tree` applied
    // onto the stale tree - resurrecting every file the tree had already lost.
    //
    // SAVEPOINT, not BEGIN, for the same reason as #96: callers pass both bare connections and
    // transactions they already opened, and a nested BEGIN is an error while a savepoint nests.
    conn.execute_batch("SAVEPOINT clear_branch_head")?;
    let outcome = (|| -> ZResult<()> {
        conn.execute(
            "UPDATE branches SET head = NULL WHERE name = ?1",
            params![branch],
        )?;
        conn.execute("DELETE FROM branch_tree WHERE branch = ?1", params![branch])?;
        conn.execute(
            "DELETE FROM branch_tree_modes WHERE branch = ?1",
            params![branch],
        )?;
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            conn.execute_batch("RELEASE clear_branch_head")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO clear_branch_head");
            let _ = conn.execute_batch("RELEASE clear_branch_head");
            Err(e)
        }
    }
}

/// Rebuild `branch_tree` for one branch from its head.
pub fn refresh_branch_tree(conn: &Connection, branch: &str) -> ZResult<()> {
    conn.execute("DELETE FROM branch_tree WHERE branch = ?1", params![branch])?;
    conn.execute(
        "DELETE FROM branch_tree_modes WHERE branch = ?1",
        params![branch],
    )?;
    let head = branch_head(conn, branch)?;
    let Some(head) = head else { return Ok(()) };
    let files = tree_at_with_mode(conn, &head)?;
    let mut stmt =
        conn.prepare("INSERT OR REPLACE INTO branch_tree(branch, path, hash) VALUES(?1, ?2, ?3)")?;
    let mut modes = conn.prepare(
        "INSERT OR REPLACE INTO branch_tree_modes(branch, path, mode) VALUES(?1, ?2, ?3)",
    )?;
    for (path, hash, mode) in &files {
        stmt.execute(params![branch, path, hash])?;
        modes.execute(params![branch, path, mode])?;
    }
    Ok(())
}

/// The mode of every path in a branch's tree.
///
/// The table is maintained by `apply_changeset_to_tree` and `refresh_branch_tree`. A store written
/// before the table existed has no rows; the first read fills it once from the head tree, then a
/// commit compares modes without walking history.
pub fn branch_modes(
    conn: &Connection,
    branch: &str,
) -> ZResult<std::collections::HashMap<String, String>> {
    let mut out = std::collections::HashMap::new();
    let mut stmt = conn.prepare("SELECT path, mode FROM branch_tree_modes WHERE branch = ?1")?;
    let rows = stmt.query_map(params![branch], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (path, mode) = row?;
        out.insert(path, mode);
    }
    if !out.is_empty() {
        return Ok(out);
    }
    let Some(head) = branch_head(conn, branch)? else {
        return Ok(out);
    };
    let files = tree_at_with_mode(conn, &head)?;
    let mut put = conn.prepare(
        "INSERT OR REPLACE INTO branch_tree_modes(branch, path, mode) VALUES(?1, ?2, ?3)",
    )?;
    for (path, _hash, mode) in files {
        put.execute(params![branch, &path, mode])?;
        out.insert(path, mode);
    }
    Ok(out)
}

/// Reachable changesets in breadth-first order: the id itself, then its parents,
/// then theirs, level by level.
///
/// `ancestors` uses a stack, so its order is depth first and the index of an id
/// says nothing about how close it is to the start. Anything that has to decide
/// which of two changesets is newer needs this order instead, because the only
/// other candidate is the clock and commits made in one burst share a timestamp.
pub fn ancestors_bfs(conn: &Connection, id: &str) -> ZResult<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(id.to_string());
    while let Some(cur) = queue.pop_front() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        out.push(cur.clone());
        let (p1, p2) = parents_of(conn, &cur)?;
        if let Some(p) = p1 {
            queue.push_back(p);
        }
        if let Some(p) = p2 {
            queue.push_back(p);
        }
    }
    Ok(out)
}

/// Reachable changesets with every parent before its children: a topological order.
///
/// `ancestors_bfs` answers "what is reachable, nearest first", and reversing it does not give a
/// topological order (#187). For a head H whose parents are A and B, where B's parent is A, BFS
/// returns `[H, A, B, C]` because A is one hop away and B is two; reversed that is `[C, B, A, H]`,
/// and B is written before A exists. Any caller that builds a structure keyed on "my parent is
/// already there" needs this order instead of a reversed BFS, and the difference only shows on the
/// histories where it matters - criss-cross merges, which git produces on its own.
///
/// Implemented as a depth-first post-order over parents: a node is emitted after everything it
/// depends on. Iterative rather than recursive because a long history would otherwise be a stack
/// overflow on the thing this program is for.
///
/// A cycle is an error, not something to walk forever. The first version of this function had no
/// check, and a `parent` chain that looped made it spin: the parent table is written by several code
/// paths, and a loop in it must be reported, not hang an export with no output. `visiting` marks the
/// nodes currently on the stack, which is exactly the set a back edge can point into.
pub fn topological_order(conn: &Connection, id: &str) -> ZResult<Vec<String>> {
    let mut out = Vec::new();
    let mut done: HashSet<String> = HashSet::new();
    let mut visiting: HashSet<String> = HashSet::new();
    // (node, parents already pushed?) so a node is revisited after its parents are emitted.
    let mut stack: Vec<(String, bool)> = vec![(id.to_string(), false)];
    while let Some((cur, expanded)) = stack.pop() {
        if expanded {
            visiting.remove(&cur);
            if done.insert(cur.clone()) {
                out.push(cur);
            }
            continue;
        }
        if done.contains(&cur) {
            continue;
        }
        if !visiting.insert(cur.clone()) {
            return Err(bad(format!(
                "the history loops: {} is its own ancestor, so there is no order to write it in",
                cur
            )));
        }
        // Pushed before the parents so they are emitted first: the stack is last-in first-out.
        stack.push((cur.clone(), true));
        let (p1, p2) = parents_of(conn, &cur)?;
        for p in [p2, p1].into_iter().flatten() {
            if !done.contains(&p) {
                stack.push((p, false));
            }
        }
    }
    Ok(out)
}
