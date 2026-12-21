//! Operation log and undo.
//!
//! Every command that moves a ref records a snapshot of all refs afterwards.
//! Undo restores the previous snapshot. Objects never move, so this is cheap:
//! no content is copied, only the pointer table.

use rusqlite::{params, Connection, OptionalExtension};

use crate::{bad, now, ZResult};

/// Snapshot of every ref the log cares about.
#[derive(Clone)]
pub struct RepoSnapshot {
    /// Name, head, and where the branch was created from.
    ///
    /// `from_branch` is carried because `restore` wrote NULL for it, so a single undo permanently
    /// erased where every branch came from (#291).
    pub branches: Vec<(String, Option<String>, Option<String>)>,
    pub current_branch: String,
    /// Name, changeset, and the tag message.
    ///
    /// The message is carried for the same reason: `restore` wrote NULL, so undoing anything
    /// discarded every tag's message (#291).
    pub tags: Vec<(String, String, Option<String>)>,
    /// Sparse patterns are repository state too: undoing `sparse set` must restore them.
    pub sparse_patterns: Option<String>,
}

/// Escape a snapshot field so a tab or a newline in a name survives the round trip (#89).
///
/// `%` goes first, or `%09` in the input would decode back to a tab.
fn escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for ch in v.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            other => out.push(other),
        }
    }
    out
}

fn unescape(v: &str) -> ZResult<String> {
    let mut out = String::with_capacity(v.len());
    let bytes = v.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(bad(format!(
                    "a snapshot field ends inside an escape: {v:?}"
                )));
            }
            let hex = &v[i + 1..i + 3];
            let ch = match hex {
                "25" => '%',
                "09" => '\t',
                "0A" => '\n',
                "0D" => '\r',
                other => {
                    return Err(bad(format!(
                        "a snapshot field holds an escape this format does not define: %{other}"
                    )))
                }
            };
            out.push(ch);
            i += 3;
        } else {
            let ch = v[i..].chars().next().unwrap_or('\u{0}');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

impl RepoSnapshot {
    pub fn capture(conn: &Connection) -> ZResult<RepoSnapshot> {
        let branches: Vec<(String, Option<String>, Option<String>)> = {
            let mut stmt =
                conn.prepare("SELECT name, head, from_branch FROM branches ORDER BY name")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let tags: Vec<(String, String, Option<String>)> = {
            let mut stmt =
                conn.prepare("SELECT name, changeset_id, message FROM tags ORDER BY name")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let current_branch = crate::store::current_branch(conn)?;
        let sparse_patterns = crate::store::get_state(conn, "sparse_patterns")?;
        Ok(RepoSnapshot {
            branches,
            current_branch,
            tags,
            sparse_patterns,
        })
    }

    pub fn restore(&self, conn: &Connection) -> ZResult<()> {
        // A branch whose unique history was reclaimed after it was deleted cannot come back. Writing
        // the head anyway produced a branch that pointed at no changeset: `undo` reported success and
        // `fsck` then found the damage. Refusing keeps the repository consistent and says why.
        for (name, head, _) in &self.branches {
            if let Some(h) = head {
                let exists: Option<i64> = conn
                    .query_row("SELECT 1 FROM changesets WHERE id = ?1", params![h], |r| {
                        r.get(0)
                    })
                    .optional()?;
                if exists.is_none() {
                    return Err(bad(format!(
                        "cannot undo: branch {} points at {}, whose history gc reclaimed after the \
                         branch was deleted; that operation can no longer be undone",
                        name, h
                    )));
                }
            }
        }
        for (name, cs, _) in &self.tags {
            let exists: Option<i64> = conn
                .query_row("SELECT 1 FROM changesets WHERE id = ?1", params![cs], |r| {
                    r.get(0)
                })
                .optional()?;
            if exists.is_none() {
                return Err(bad(format!(
                    "cannot undo: tag {} points at {}, whose history gc reclaimed",
                    name, cs
                )));
            }
        }
        for (name, head, from_branch) in &self.branches {
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(name) DO UPDATE SET head = excluded.head,
                                                from_branch = excluded.from_branch",
                params![name, head, now(), from_branch],
            )?;
            // Undo moves a head, so the derived tree has to follow. Missing this
            // made `fsck` report a stale tree after any undo, and `status` then
            // reported already-committed files as new.
            crate::store::refresh_branch_tree(conn, name)?;
        }
        // Branches created after the snapshot are removed.
        let keep: Vec<String> = self.branches.iter().map(|(n, _, _)| n.clone()).collect();
        let existing: Vec<String> = {
            let mut stmt = conn.prepare("SELECT name FROM branches")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        for name in existing {
            if !keep.contains(&name) {
                conn.execute("DELETE FROM branches WHERE name = ?1", params![name])?;
                conn.execute("DELETE FROM branch_tree WHERE branch = ?1", params![name])?;
            }
        }
        conn.execute("DELETE FROM tags", [])?;
        for (name, cs, message) in &self.tags {
            conn.execute(
                "INSERT INTO tags(name, changeset_id, message, created_at) VALUES(?1, ?2, ?3, ?4)",
                params![name, cs, message, now()],
            )?;
        }
        crate::store::set_state(conn, "current_branch", &self.current_branch)?;
        // A V2/V3 snapshot predates sparse patterns. Writing an empty value for it would
        // silently clear a scope the user set after that operation was recorded.
        if let Some(patterns) = &self.sparse_patterns {
            crate::store::sparse::SparseScope::parse(patterns)?;
            crate::store::set_state(conn, "sparse_patterns", patterns)?;
        }
        Ok(())
    }

    fn encode(&self) -> String {
        // `V2` first, then every field escaped (#89). The first format wrote names raw into a
        // tab-separated, line-based text, so a branch named with a tab or a newline produced a line
        // that could not be parsed; `decode` then dropped it and `restore` deleted every branch it
        // did not see. A branch is a name a person can type - `$'a\tb'` is a legal one - so the
        // format has to carry it, not hope it does not appear.
        // `V3` adds the branch origin and the tag message; `V2` is still read, with those two
        // fields absent (#291). A snapshot is written and read by the same binary in practice -
        // it lives inside the `operations` row that the same command wrote - so bumping the marker
        // cannot strand an old snapshot; the reader accepts both anyway, because a rollback to an
        // older gesta must not make its own log unreadable.
        let mut s = String::from("V4\n");
        s.push_str(&format!("B\t{}\n", escape(&self.current_branch)));
        for (n, h, from) in &self.branches {
            s.push_str(&format!(
                "R\t{}\t{}\t{}\n",
                escape(n),
                h.as_deref().map(escape).unwrap_or_else(|| "-".into()),
                from.as_deref().map(escape).unwrap_or_else(|| "-".into())
            ));
        }
        for (n, c, m) in &self.tags {
            s.push_str(&format!(
                "T\t{}\t{}\t{}\n",
                escape(n),
                escape(c),
                m.as_deref().map(escape).unwrap_or_else(|| "-".into())
            ));
        }
        if let Some(patterns) = &self.sparse_patterns {
            s.push_str(&format!("S\t{}\n", escape(patterns)));
        }
        s
    }

    /// Decode a snapshot.
    ///
    /// A line this cannot read is an error, never a line to skip (#89). Skipping is what made the
    /// old format dangerous: `restore` deletes every branch the snapshot does not name, so a branch
    /// dropped here was a branch deleted - silently, by an undo the user asked for to get their work
    /// back. `V2` is escaped and strict; anything else is read as V1, also strictly.
    fn decode(s: &str) -> ZResult<RepoSnapshot> {
        let mut lines = s.lines();
        let first = lines.next().unwrap_or("");
        // `V3` carries the branch origin and the tag message; in `V2` those columns are absent, so
        // the arms below take the short form and leave both `None` - which is what a snapshot written
        // before #291 held anyway (#291).
        let escaped = first == "V2" || first == "V3" || first == "V4";
        if !escaped && !first.starts_with('B') {
            return Err(bad(format!(
                "the operation snapshot does not start with a branch line or a V2 marker; the first \
                 line is {:?}",
                first
            )));
        }

        let mut snap = RepoSnapshot {
            branches: Vec::new(),
            current_branch: String::new(),
            tags: Vec::new(),
            sparse_patterns: None,
        };
        let mut saw_branch = false;
        let all = if escaped {
            lines.collect::<Vec<_>>()
        } else {
            std::iter::once(first).chain(lines).collect()
        };
        for line in all {
            let f: Vec<&str> = line.split('\t').collect();
            let un = |v: &str| -> ZResult<String> {
                if escaped {
                    unescape(v)
                } else {
                    Ok(v.to_string())
                }
            };
            match f.as_slice() {
                ["B", b] => {
                    snap.current_branch = un(b)?;
                    saw_branch = true;
                }
                ["R", n, h] => {
                    snap.branches
                        .push((un(n)?, if *h == "-" { None } else { Some(un(h)?) }, None))
                }
                ["R", n, h, from] => snap.branches.push((
                    un(n)?,
                    if *h == "-" { None } else { Some(un(h)?) },
                    if *from == "-" { None } else { Some(un(from)?) },
                )),
                ["T", n, c] => snap.tags.push((un(n)?, un(c)?, None)),
                ["T", n, c, m] => {
                    snap.tags
                        .push((un(n)?, un(c)?, if *m == "-" { None } else { Some(un(m)?) }))
                }
                ["S", patterns] if first == "V4" => {
                    snap.sparse_patterns = Some(un(patterns)?);
                }
                other => {
                    return Err(bad(format!(
                        "the operation snapshot holds a line this cannot read ({} field(s): {:?});                          refusing rather than skipping it, because `restore` deletes every branch \
                         the snapshot does not name",
                        other.len(),
                        line
                    )));
                }
            }
        }
        // A V4 snapshot always knows the scope, including "there was none": a missing
        // `sparse_patterns` row encodes no S line, and undo must clear a scope set after
        // the operation. V2/V3 predate sparse patterns, so they keep None (leave it alone).
        if first == "V4" && snap.sparse_patterns.is_none() {
            snap.sparse_patterns = Some(String::new());
        }
        if !saw_branch {
            return Err(bad(
                "the operation snapshot has no current-branch line; defaulting it would silently \
                 move the user onto a branch they were not on",
            ));
        }
        Ok(snap)
    }
}

/// Materialise saved ref state while respecting the sparse scope recorded in that snapshot.
fn materialise_snapshot(
    conn: &Connection,
    root: &std::path::Path,
    branch: &str,
) -> ZResult<(usize, usize)> {
    let scope = crate::store::sparse::SparseScope::load(conn)?;
    if scope.is_empty() || crate::store::branch_head(conn, branch)?.is_none() {
        crate::repo::materialise(conn, root, branch)
    } else {
        scope.checkout_sparse(conn, root, branch, false)
    }
}

/// Record an operation. Call AFTER the mutation, with the resulting state.
///
/// Undo restores the snapshot of the operation before this one, which is the only reading
/// that stays true whether a command records before or after it acts. This function records
/// after, so the row describes what the operation produced.
pub fn record(
    conn: &Connection,
    kind: &str,
    target: Option<&str>,
    detail: Option<&str>,
) -> ZResult<i64> {
    // Every step inside one transaction (#86). Reading `MAX(id)` and inserting afterwards, on two
    // connections, lets both read the same parent and insert under it, forking the chain `undo`
    // walks by id order. Both snapshots survive, so this is not data loss - it is undo returning
    // operations in an order that is not the order they happened, which is worse than an error
    // because it looks like an answer.
    // IMMEDIATE, not the deferred default (#86). Deferred takes the write lock only at the first
    // write, so two records can both read `MAX(id)` under a shared lock and then both try to
    // upgrade - which SQLite answers with `database is locked`, not with a wait. Measured: 8 threads
    // x 5 records gave `DatabaseBusy` on every thread. IMMEDIATE takes the write lock up front, so
    // the second caller waits and reads the parent the first one committed.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = record_in(conn, kind, target, detail);
    match outcome {
        Ok(id) => {
            conn.execute_batch("COMMIT")?;
            Ok(id)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Record an operation inside a transaction the caller already holds.
///
/// A caller that is rewriting history (#85) has its own transaction open, and starting a second one
/// on the same connection is an error, not a nested savepoint. This is the part that has to be
/// inside the caller's transaction so the log entry and the change land together.
pub fn record_in(
    tx: &rusqlite::Connection,
    kind: &str,
    target: Option<&str>,
    detail: Option<&str>,
) -> ZResult<i64> {
    let snap = RepoSnapshot::capture(tx)?;
    let parent: Option<i64> = tx
        .query_row("SELECT MAX(id) FROM operations", [], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .optional()?
        .flatten();
    tx.execute(
        "INSERT INTO operations(parent_op, kind, target, detail, snapshot, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![parent, kind, target, detail, snap.encode(), now()],
    )?;
    Ok(tx.last_insert_rowid())
}

pub struct Operation {
    pub id: i64,
    pub kind: String,
    pub target: Option<String>,
    pub detail: Option<String>,
    pub created_at: i64,
    /// Whether an `undo` has already taken this operation out of effect. Without it the log reads
    /// the same before and after an undo, so it describes what once happened rather than what is.
    pub undone: bool,
}

pub fn list(conn: &Connection, limit: usize) -> ZResult<Vec<Operation>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, target, detail, created_at, undone FROM operations
         ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit as i64], |r| {
            Ok(Operation {
                id: r.get(0)?,
                kind: r.get(1)?,
                target: r.get(2)?,
                detail: r.get(3)?,
                created_at: r.get(4)?,
                undone: r.get::<_, i64>(5)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// One ref's position at one operation, for `reflog`.
#[derive(Clone)]
pub struct ReflogEntry {
    pub op_id: i64,
    pub kind: String,
    pub created_at: i64,
    /// Ref name, e.g. `main` for a branch or `v1.0` for a tag.
    pub ref_name: String,
    /// New position: a changeset id, or empty for a branch with no head yet.
    pub position: Option<String>,
    /// The previous position of this ref in the chain, which is what `git reflog` calls the old value.
    pub previous: Option<String>,
}

/// Every operation with the position of every ref at that moment, newest first.
///
/// The snapshot column has held this answer since undo was written; `ops` shows the operation and
/// throws the snapshot away, so a branch head that moved could only be recovered by opening the
/// database. This reads the same rows and decodes them.
pub fn reflog(conn: &Connection, limit: usize) -> ZResult<Vec<ReflogEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, snapshot, created_at FROM operations ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit as i64], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;

    // A snapshot is the state AFTER its operation, so the position a ref moved *from* is its value in
    // the next OLDER snapshot. Both passes walk the rows in the order SQL returned them - newest
    // first - carrying what this row saw forward to the row below it.
    //
    // The first attempt here had the direction right and the label wrong: it carried the newer value
    // forward, so `commit lost` printed `csb50a1 -> csb50a1` - a commit that reports its own result as
    // its previous value, which is a reflog that says nothing moved.
    let mut seen_newer: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut rows_newest_first: Vec<Vec<ReflogEntry>> = Vec::new();
    for row in rows {
        let (id, kind, snap_text, created_at) = row?;
        let snap = RepoSnapshot::decode(&snap_text)?;
        let mut here: Vec<ReflogEntry> = Vec::new();
        let mut tag_positions: Vec<(String, Option<String>)> = Vec::new();
        for (name, head, _from) in &snap.branches {
            here.push(ReflogEntry {
                op_id: id,
                kind: kind.clone(),
                created_at,
                ref_name: name.clone(),
                position: head.clone(),
                previous: None,
            });
        }
        // Tags keep their message in the snapshot; a tag's position is the changeset it names.
        for (name, cs, _msg) in &snap.tags {
            let full = format!("refs/tags/{name}");
            here.push(ReflogEntry {
                op_id: id,
                kind: kind.clone(),
                created_at,
                ref_name: full.clone(),
                position: Some(cs.clone()),
                previous: None,
            });
            tag_positions.push((full, Some(cs.clone())));
        }
        // `previous` is what the row below (older) will report as this ref's position, so it is filled
        // when that row is read. Anything the newer row saw is kept for the refs that vanish from a
        // snapshot entirely (a deleted branch is absent from every older snapshot).
        let mut carried: std::collections::HashMap<String, Option<String>> =
            std::collections::HashMap::new();
        for e in &here {
            carried.insert(e.ref_name.clone(), e.position.clone());
        }
        for (name, pos) in tag_positions {
            carried.insert(name, pos);
        }
        rows_newest_first.push(here);
        let mut merged = std::mem::take(&mut seen_newer);
        for (k, v) in carried {
            merged.insert(k, v);
        }
        seen_newer = merged;
    }
    // Second pass: the older row is the one that knows what the newer row moved away from.
    for i in 0..rows_newest_first.len() {
        if i + 1 >= rows_newest_first.len() {
            continue;
        }
        let older = rows_newest_first[i + 1].clone();
        let older_positions: std::collections::HashMap<String, Option<String>> = older
            .iter()
            .map(|e| (e.ref_name.clone(), e.position.clone()))
            .collect();
        for e in rows_newest_first[i].iter_mut() {
            e.previous = older_positions.get(&e.ref_name).cloned().flatten();
        }
    }
    // The rows arrived newest-first and `previous` was resolved in that pass, so the order is already
    // what a reflog shows. Reversing it here would put the oldest operation first while `old`/`new`
    // still described the newest, which reads as a ref that moved backwards.
    Ok(rows_newest_first.into_iter().flatten().collect())
}

/// Undo the most recent operation. Returns a description of what was undone.
///
/// The snapshot of the *previous* operation is what gets restored, so a chain of
/// `undo` calls walks backwards through history one step at a time.
/// Undo the last operation.
///
/// The snapshot restores branch heads and tags. That is only half the state: a head that
/// moves backwards leaves the working tree describing a different commit, so the tree has
/// to be re-materialised or the repository says one thing and the disk another. Three
/// defects lived here, all found by running a real session rather than a test:
///
/// 1. The working tree was never touched, so after undoing a commit that deleted a file,
///    the head claimed the file existed and the disk did not have it. `fsck` was clean,
///    because it compares the stored tree with a rebuild from history and never looks at
///    the disk.
/// 2. The log row was deleted, so a second undo walked further back instead of redoing.
///    Undo claimed to be reversible in both directions and was not.
/// 3. Nothing recorded that an operation had been undone, so `ops` showed a history that
///    no longer matched what happened.
///
/// The fix keeps the row and marks it, so undo becomes a pointer moving along the log, and
/// re-materialises the tree so the disk follows the head.
/// The same undo, told whether the working tree follows the head.
///
/// `--keep` is the soft reset this program had no name for: on `undo-and-redo` the task asks to
/// undo a commit and keep the change, and the only undo available moved the disk back with the
/// branch, so `gesta commit` then answered "nothing to snapshot". Measured by hand before this was
/// added: after `gesta undo` the file held the previous version again.
/// How many operations are kept before `gc` drops the oldest ones.
///
/// jj's operation log has no garbage collection for its own data, and says so. Copying that would
/// give a repository a table that grows with every command forever: measured here, one operation is
/// about 34 bytes of snapshot plus the row, so 200 commits is 6.8 KB - small, but it is forever, and
/// a busy repository makes thousands of operations a day through `branch switch`, `undo` and merges.
///
/// 1,000 is deep enough for any undo a person reaches for by hand and small enough to stay a
/// rounding error: about 34 KB. The gc floor is preserved rather than recomputed, see `prune`.
pub const KEEP_OPERATIONS: usize = 1000;

/// Drop operations older than the keep window, returning how many rows went.
///
/// Two things are never dropped, and both are why this cannot be a plain `DELETE ... WHERE id <`:
///
/// - **The row the next undo would restore from.** `undo_with` reads the newest row with `undone = 0`
///   and then the newest row below it. If the floor cut through that pair, `undo` would restore a
///   snapshot from a state nobody was ever in, or find nothing and refuse to undo a fresh change.
/// - **Every row at or above the floor** recorded in `repo_state`. The floor only moves forward, so
///   a second `gc` cannot renumber what an in-flight reader was told about.
pub fn prune(conn: &Connection, keep: usize) -> ZResult<u64> {
    // The pair `undo_with` would use: the newest effective op and the one below it.
    let newest: Option<i64> = conn
        .query_row(
            "SELECT id FROM operations WHERE undone = 0 ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let below: Option<i64> = match newest {
        Some(id) => conn
            .query_row(
                "SELECT id FROM operations WHERE id < ?1 AND undone = 0 ORDER BY id DESC LIMIT 1",
                params![id],
                |r| r.get(0),
            )
            .optional()?,
        None => None,
    };

    // The window is by id, and ids only ever grow, so the floor is the id at position `keep` from
    // the top. `MAX(id) - keep` would be wrong after a delete, because the removed ids never come
    // back: the count is the honest measure.
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM operations", [], |r| r.get(0))?;
    if total as usize <= keep {
        return Ok(0);
    }
    let cutoff: Option<i64> = conn
        .query_row(
            "SELECT id FROM operations ORDER BY id DESC LIMIT 1 OFFSET ?1",
            params![keep as i64],
            |r| r.get(0),
        )
        .optional()?;
    let Some(mut cutoff) = cutoff else {
        return Ok(0);
    };

    // Never cut through the undo pair: the floor has to sit strictly below both.
    for protected in [newest, below].into_iter().flatten() {
        if cutoff >= protected {
            cutoff = protected - 1;
        }
    }
    if cutoff <= 0 {
        return Ok(0);
    }

    let removed = conn.execute("DELETE FROM operations WHERE id <= ?1", params![cutoff])?;
    if removed > 0 {
        // Later undo walks compare against ids that no longer exist; that is fine because the
        // comparison is `id <` against a live row, and the oldest surviving row simply becomes the
        // end of the chain. What is not fine is leaving `parent_op` pointing at a removed row and
        // reading as a broken link, so the oldest survivor is re-rooted here.
        conn.execute(
            "UPDATE operations SET parent_op = NULL
             WHERE id = (SELECT MIN(id) FROM operations)",
            [],
        )?;
        conn.execute(
            "INSERT INTO repo_state(key, value) VALUES('ops.floor', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![cutoff.to_string()],
        )?;
    }
    Ok(removed as u64)
}

/// The id below which operations have been pruned, or 0 when nothing ever was.
pub fn floor(conn: &Connection) -> ZResult<i64> {
    Ok(conn
        .query_row(
            "SELECT value FROM repo_state WHERE key = 'ops.floor'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

pub fn undo_with(
    conn: &Connection,
    root: &std::path::Path,
    keep_worktree: bool,
) -> ZResult<String> {
    // The newest operation still in effect.
    let last: Option<(i64, String, Option<String>)> = conn
        .query_row(
            "SELECT id, kind, target FROM operations WHERE undone = 0 ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((id, kind, target)) = last else {
        return Err(bad(
            "nothing to undo: every operation is already undone".to_string()
        ));
    };

    // The state to restore is the one recorded before this operation took effect. Callers do
    // not agree on when they record (a commit records after moving the head, a branch delete
    // records before removing it), so the previous effective row is the only description of
    // "before" that is true either way.
    let before: Option<String> = conn
        .query_row(
            "SELECT snapshot FROM operations WHERE id < ?1 AND undone = 0
             ORDER BY id DESC LIMIT 1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?;

    // No predecessor has two meanings, and they are opposite.
    //
    // Before `ops::prune` existed, `None` could only mean "this is the first operation ever", so
    // restoring the initial state was right: undo a `init` and an empty repository is the truth.
    // Once the log is collected, `None` also means "the row that described the state before this one
    // was pruned", and restoring the initial state then is catastrophic: it deletes every branch and
    // empties the head. Reproduced on a store whose log was cut to one row:
    //
    //     $ gesta undo
    //     undid branch create keepme (operation 2, 0 file(s) written, 1 removed)
    //     $ gesta branch list
    //     * main             (empty)
    //
    // `keepme` was gone and `main` had no head. A repository that answers "undone" while holding
    // less than it did is worse than one that refuses.
    if before.is_none() && floor(conn)? > 0 {
        return Err(bad(format!(
            "operation {} cannot be undone: the log was collected below operation {}, so the state \
             before this one was never kept. Nothing was changed. Use `git`-style inspection (`gesta \
             log`, `gesta status`) or restore a backup; a blind undo here would empty every branch.",
            id,
            floor(conn)?
        )));
    }

    let tx = conn.unchecked_transaction()?;
    match before {
        Some(s) => RepoSnapshot::decode(&s)?.restore(&tx)?,
        None => RepoSnapshot {
            branches: vec![("main".into(), None, None)],
            current_branch: "main".into(),
            tags: Vec::new(),
            // The initial state has no sparse scope. Leaving this None would make undo of the
            // first sparse set do nothing to the scope, because restore only writes a Some value.
            sparse_patterns: Some(String::new()),
        }
        .restore(&tx)?,
    }
    // The row stays and is marked, so a second undo walks further back and a redo can step
    // forward. Deleting it made undo one way while claiming to be reversible both ways.
    tx.execute(
        "UPDATE operations SET undone = 1 WHERE id = ?1",
        params![id],
    )?;
    tx.commit()?;

    // The head moved, so the disk has to follow. Skipping this left a file the head claims
    // exists missing from the working tree, and `fsck` was clean because it never looks at
    // the disk.
    //
    // A failure here is reported, not swallowed (#88). `unwrap_or(0)` returned success and the
    // message "undid ... (operation N, 0 file(s) written)" after the head had already moved and the
    // disk had not: the exact inconsistency this step exists to prevent, announced as a success. The
    // operation cannot be rolled back at this point - it is committed and the head is on the old
    // state - so the message says what is true: the log moved, the files did not.
    let branch: String = crate::store::current_branch(conn)?;
    let written = if keep_worktree {
        // The head moved and the disk did not. Reported as zero files so the message cannot claim
        // work that was deliberately skipped.
        (0usize, 0usize)
    } else {
        match materialise_snapshot(conn, root, &branch) {
            Ok(n) => n,
            Err(e) => {
                return Err(bad(format!(
            "operation {} was undone in the log, but the working tree could not be brought back \
                 to branch '{}' and the files on disk no longer match the head: {}. The undo is in \
                 the log; run `gesta status` to see what the tree is missing.",
            id, branch, e
        )))
            }
        }
    };

    let what = match &target {
        Some(t) => format!("{} {}", kind, t),
        None => kind.clone(),
    };
    if keep_worktree {
        return Ok(format!(
            "undid {} (operation {}); the working tree was left as it was",
            what, id
        ));
    }
    Ok(format!(
        "undid {} (operation {}, {} file(s) written, {} removed)",
        what, id, written.0, written.1
    ))
}

/// Put back the most recently undone operation.
pub fn redo(conn: &Connection, root: &std::path::Path) -> ZResult<String> {
    // The newest undo is the row with the LOWEST id among the undone ones (#272).
    //
    // Undo marks rows in descending order: operations 1..5, undo takes 5, then 4. So after two
    // undos the undone rows are {4, 5} and the most recent undo is 4, not 5. Taking the highest
    // replayed 5 first: there is no undone=0 row after 5, so the fallback jumped the head straight
    // to that changeset while operation 4 was still undone, and `log` and the branch disagreed.
    // Redo is a stack, so it pops in the order the undos pushed.
    let next: Option<(i64, String, Option<String>, String)> = conn
        .query_row(
            "SELECT id, kind, target, snapshot FROM operations
             WHERE undone = 1 ORDER BY id ASC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;

    let Some((id, kind, target, _before)) = next else {
        return Err(bad("nothing to redo".to_string()));
    };

    // Redoing means going back to the state this operation produced. That state is the
    // snapshot of the next operation that is still in effect, because that one recorded
    // what it found, which is what this operation left behind.
    let after: Option<String> = conn
        .query_row(
            "SELECT snapshot FROM operations WHERE id > ?1 AND undone = 0
             ORDER BY id ASC LIMIT 1",
            params![id],
            |r| r.get::<_, String>(0),
        )
        .optional()?;

    let tx = conn.unchecked_transaction()?;
    match after {
        Some(s) => RepoSnapshot::decode(&s)?.restore(&tx)?,
        None => {
            // The last operation in the log: restoring what it produced means pointing the
            // branch at the changeset it created.
            let cs = target.clone().filter(|t| t.starts_with("cs"));
            match cs {
                Some(c) => {
                    let branch: String = crate::store::current_branch(conn)?;
                    crate::store::set_branch_head(&tx, &branch, &c)?;
                }
                None => RepoSnapshot::decode(&_before)?.restore(&tx)?,
            }
        }
    }
    tx.execute(
        "UPDATE operations SET undone = 0 WHERE id = ?1",
        params![id],
    )?;
    tx.commit()?;

    let branch: String = crate::store::current_branch(conn)?;
    // Reported for the same reason as in `undo` (#88): the redo is already committed, so a silent
    // failure here leaves the head ahead of the disk and calls it a success.
    let written = materialise_snapshot(conn, root, &branch).map_err(|e| {
        bad(format!(
            "operation {} was redone in the log, but the working tree could not be brought back to \
             branch '{}' and the files on disk no longer match the head: {}",
            id, branch, e
        ))
    })?;
    let what = match &target {
        Some(t) => format!("{} {}", kind, t),
        None => kind.clone(),
    };
    Ok(format!(
        "redid {} (operation {}, {} file(s) written, {} removed)",
        what, id, written.0, written.1
    ))
}

/// Put back the most recently undone operation.
/// Best-effort removal of empty directories under `root`, bottom-up.
/// Silently ignores non-empty directories and errors.
#[allow(dead_code)]
pub fn remove_empty_dirs_if_any(root: &std::path::Path) {
    use std::fs;
    let mut dirs: Vec<_> = fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    while let Some(dir) = dirs.pop() {
        if dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&dir) {
                for e in entries.flatten() {
                    dirs.push(e.path());
                }
            }
            let _ = fs::remove_dir(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::mem_db;

    /// Fill the log directly so the test does not need a thousand real commits.
    fn push_ops(conn: &Connection, n: usize) {
        for i in 0..n {
            let snap = RepoSnapshot {
                branches: vec![("main".into(), Some(format!("cs{i}")), None)],
                current_branch: "main".into(),
                tags: vec![],
                sparse_patterns: None,
            };
            conn.execute(
                "INSERT INTO operations(parent_op, kind, target, detail, snapshot, created_at)
                 VALUES(NULL, 'commit', NULL, NULL, ?1, ?2)",
                params![snap.encode(), i as i64],
            )
            .unwrap();
        }
    }

    fn count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM operations", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn prune_keeps_the_window_and_never_cuts_the_undo_pair() {
        let conn = mem_db();
        push_ops(&conn, 50);
        assert_eq!(count(&conn), 50);

        // Under the window: nothing goes, so a short history keeps its whole undo chain.
        assert_eq!(prune(&conn, 100).unwrap(), 0);
        assert_eq!(count(&conn), 50);

        // Over it: the oldest rows go, the newest `keep` stay. The newest effective op is 50 and the
        // one below it is 49, so a floor of 40 must not touch either.
        assert_eq!(prune(&conn, 10).unwrap(), 40);
        assert_eq!(count(&conn), 10);
        let oldest: i64 = conn
            .query_row("SELECT MIN(id) FROM operations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(oldest, 41, "the newest 10 ids are kept");
        // The oldest survivor is re-rooted, so the chain has no dangling parent pointer.
        let parent: Option<i64> = conn
            .query_row(
                "SELECT parent_op FROM operations WHERE id = ?1",
                params![oldest],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            parent.is_none(),
            "the oldest surviving row cannot point at a dropped one"
        );
    }

    #[test]
    fn prune_refuses_a_floor_that_would_break_the_next_undo() {
        // A window smaller than the undo pair itself: with `keep = 1` the cutoff would sit on top of
        // the row the next undo reads, so the floor is pulled below it. Undo still works afterwards,
        // which is the property that matters - the log is an optimisation for undo, not the reverse.
        let conn = mem_db();
        push_ops(&conn, 5);
        let removed = prune(&conn, 1).unwrap();
        assert!(
            removed < 4,
            "kept {removed} removed, but the undo pair must survive"
        );
        assert!(count(&conn) >= 2, "at least the undo pair is always kept");
        assert!(
            floor(&conn).unwrap() > 0,
            "the floor is recorded for the next gc"
        );
    }

    #[test]
    fn the_floor_only_moves_forward() {
        // A second prune with a wider window must not renumber past the first floor: an in-flight
        // reader was told ids below it are gone.
        let conn = mem_db();
        push_ops(&conn, 40);
        prune(&conn, 10).unwrap();
        let first = floor(&conn).unwrap();
        prune(&conn, 5).unwrap();
        let second = floor(&conn).unwrap();
        assert!(
            second >= first,
            "floor went backwards: {first} then {second}"
        );
    }

    #[test]
    fn an_empty_log_prunes_to_nothing_rather_than_failing() {
        let conn = mem_db();
        assert_eq!(prune(&conn, 10).unwrap(), 0);
        assert_eq!(floor(&conn).unwrap(), 0);
    }

    #[test]
    fn snapshot_roundtrips_through_encode() {
        let snap = RepoSnapshot {
            branches: vec![
                ("main".into(), Some("cs1".into()), None),
                ("dev".into(), None, Some("main".into())),
            ],
            current_branch: "dev".into(),
            tags: vec![("v1.0".into(), "cs1".into(), Some("release".into()))],
            sparse_patterns: Some("src/**".into()),
        };
        let back = RepoSnapshot::decode(&snap.encode()).unwrap();
        assert_eq!(back.current_branch, "dev");
        assert_eq!(back.branches.len(), 2);
        assert_eq!(back.sparse_patterns.as_deref(), Some("src/**"));
        assert_eq!(
            back.tags,
            vec![(
                "v1.0".to_string(),
                "cs1".to_string(),
                Some("release".to_string())
            )]
        );
    }

    #[test]
    fn record_and_undo_restores_the_previous_head() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undoold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for id in ["cs1", "cs2"] {
            conn.execute(
                "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,'m','a',1,'committed',NULL,'main')",
                params![id],
            )
            .unwrap();
        }

        // Exactly what the CLI does: move the head, then record. So each row holds the state
        // the operation produced, and undo walks to the previous row.
        conn.execute("UPDATE branches SET head='cs1' WHERE name='main'", [])
            .unwrap();
        record(&conn, "commit", Some("cs1"), None).unwrap();
        conn.execute("UPDATE branches SET head='cs2' WHERE name='main'", [])
            .unwrap();
        record(&conn, "commit", Some("cs2"), None).unwrap();

        let msg = undo_with(&conn, &dir, false).unwrap();
        assert!(msg.contains("commit"), "{}", msg);
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap().as_deref(),
            Some("cs1"),
            "undo must land on the state the first commit produced"
        );

        // The row stays marked, so redo can step forward again.
        redo(&conn, &dir).unwrap();
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap().as_deref(),
            Some("cs2"),
            "redo must restore the undone operation"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_restores_the_sparse_scope_and_redo_puts_it_back() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undo-sparse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::store::set_state(&conn, "sparse_patterns", "src/**").unwrap();
        record(&conn, "sparse set", None, Some("docs/**")).unwrap();
        crate::store::set_state(&conn, "sparse_patterns", "docs/**").unwrap();
        record(&conn, "sparse set", None, Some("docs/**")).unwrap();
        undo_with(&conn, &dir, false).unwrap();
        assert_eq!(
            crate::store::get_state(&conn, "sparse_patterns")
                .unwrap()
                .as_deref(),
            Some("src/**")
        );
        redo(&conn, &dir).unwrap();
        assert_eq!(
            crate::store::get_state(&conn, "sparse_patterns")
                .unwrap()
                .as_deref(),
            Some("docs/**")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_of_the_first_operation_clears_its_sparse_scope_without_a_baseline() {
        let conn = mem_db();
        let dir =
            std::env::temp_dir().join(format!("gesta-first-op-sparse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::store::set_state(&conn, "sparse_patterns", "docs/**").unwrap();
        record(&conn, "sparse set", None, Some("docs/**")).unwrap();
        undo_with(&conn, &dir, false).unwrap();
        assert_eq!(
            crate::store::get_state(&conn, "sparse_patterns")
                .unwrap()
                .as_deref(),
            Some(""),
            "undoing the only operation must restore the initial empty scope"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_of_the_first_sparse_set_clears_a_scope_that_never_existed() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-first-sparse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        record(&conn, "commit", None, None).unwrap();
        crate::store::set_state(&conn, "sparse_patterns", "docs/**").unwrap();
        record(&conn, "sparse set", None, Some("docs/**")).unwrap();
        undo_with(&conn, &dir, false).unwrap();
        assert_eq!(
            crate::store::get_state(&conn, "sparse_patterns")
                .unwrap()
                .as_deref(),
            Some(""),
            "undo must clear the scope when the snapshot predates any sparse row"
        );
        redo(&conn, &dir).unwrap();
        assert_eq!(
            crate::store::get_state(&conn, "sparse_patterns")
                .unwrap()
                .as_deref(),
            Some("docs/**")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_snapshot_does_not_clear_a_sparse_scope_it_never_carried() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-old-sparse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::store::set_state(&conn, "sparse_patterns", "docs/**").unwrap();
        let old = RepoSnapshot {
            branches: vec![("main".to_string(), None, None)],
            current_branch: "main".to_string(),
            tags: Vec::new(),
            sparse_patterns: None,
        };
        old.restore(&conn).unwrap();
        assert_eq!(
            crate::store::get_state(&conn, "sparse_patterns")
                .unwrap()
                .as_deref(),
            Some("docs/**")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_refuses_a_branch_whose_history_was_reclaimed() {
        // A branch delete reclaims the commits the branch alone held. Undo used to write the old
        // head anyway, producing a branch that pointed at no changeset; this refuses instead.
        let conn = mem_db();
        let snapshot = RepoSnapshot {
            branches: vec![("feat".to_string(), Some("gone".to_string()), None)],
            current_branch: "main".to_string(),
            tags: Vec::new(),
            sparse_patterns: None,
        };
        let err = snapshot
            .restore(&conn)
            .expect_err("a head whose changeset is gone must not be written");
        assert!(
            err.to_string().contains("reclaimed"),
            "the refusal must say what happened: {err}"
        );
        let feat: Option<String> = conn
            .query_row("SELECT name FROM branches WHERE name='feat'", [], |r| {
                r.get(0)
            })
            .optional()
            .unwrap();
        assert!(
            feat.is_none(),
            "the refused restore must not create the branch"
        );
    }

    #[test]
    fn the_log_says_which_operations_are_already_undone() {
        // The rows carried the flag since undo became reversible, but `ops` selected five columns
        // and threw it away, so the log read the same before and after an undo: a commit that had
        // been taken out of effect was listed exactly like one still in force.
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-ops-undone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs1','m','a',1,'committed',NULL,'main')",
            [],
        )
        .unwrap();
        conn.execute("UPDATE branches SET head='cs1' WHERE name='main'", [])
            .unwrap();
        record(&conn, "commit", Some("cs1"), None).unwrap();

        let before = list(&conn, 10).unwrap();
        assert_eq!(before.len(), 1);
        assert!(!before[0].undone, "a fresh operation is in effect");

        undo_with(&conn, &dir, false).unwrap();
        let after = list(&conn, 10).unwrap();
        assert_eq!(after.len(), 1, "undo keeps the row, it does not delete it");
        assert!(
            after[0].undone,
            "the log still reports an undone commit as in effect"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_without_operations_is_an_error() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undoerr-{}", std::process::id()));
        let err = undo_with(&conn, &dir, false).unwrap_err().to_string();
        assert!(err.contains("nothing to undo"), "got: {}", err);
    }

    #[test]
    fn undo_refuses_when_the_log_was_collected_below_the_operation() {
        // Before `prune`, "no previous row" could only mean "this is the first operation ever", so
        // restoring the initial state was correct. After a prune it also means "the row describing
        // the state before this one is gone", and restoring the initial state then deletes every
        // branch. Measured on a store with one surviving operation:
        //
        //     undid branch create keepme (operation 2, 0 file(s) written, 1 removed)
        //     * main             (empty)
        //
        // so `keepme` vanished and `main` had no head, from a command that reported success.
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undo-floor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let snap = RepoSnapshot {
            branches: vec![("main".into(), Some("cs1".into()), None)],
            current_branch: "main".into(),
            tags: vec![],
            sparse_patterns: None,
        };
        conn.execute(
            "INSERT INTO operations(parent_op, kind, target, detail, snapshot, created_at)
             VALUES(NULL, 'branch create', 'keepme', NULL, ?1, 1)",
            params![snap.encode()],
        )
        .unwrap();
        // A floor above that only row: a prune cut the log below this operation.
        conn.execute(
            "INSERT OR REPLACE INTO repo_state(key, value) VALUES('ops.floor', '99')",
            [],
        )
        .unwrap();

        let err = undo_with(&conn, &dir, false).unwrap_err().to_string();
        assert!(
            err.contains("cannot be undone") && err.contains("collected below operation 99"),
            "undo must refuse rather than empty the repository, got: {err}"
        );
        // Nothing was marked undone, so a later fix or a backup restore can still undo it.
        let undone: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM operations WHERE undone = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(undone, 0, "a refused undo must not touch the log");

        // And with no floor the same log undoes normally: the refusal is about the floor.
        conn.execute("DELETE FROM repo_state WHERE key = 'ops.floor'", [])
            .unwrap();
        assert!(
            undo_with(&conn, &dir, false).is_ok(),
            "without a floor this is the first operation ever and undo must proceed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_restores_branch_creation() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undobr-{}", std::process::id()));
        record(&conn, "branch create", Some("dev"), None).unwrap();
        conn.execute(
            "INSERT INTO branches(name,head,created_at,from_branch) VALUES('dev',NULL,0,'main')",
            [],
        )
        .unwrap();
        record(&conn, "branch create", Some("dev"), None).unwrap();

        undo_with(&conn, &dir, false).unwrap();
        let exists: Option<String> = conn
            .query_row("SELECT name FROM branches WHERE name='dev'", [], |r| {
                r.get(0)
            })
            .optional()
            .unwrap();
        assert_eq!(
            exists, None,
            "a branch created after the snapshot is removed by undo"
        );
    }

    #[test]
    fn operations_are_listed_newest_first() {
        let conn = mem_db();
        record(&conn, "commit", Some("cs1"), None).unwrap();
        record(&conn, "branch create", Some("dev"), None).unwrap();
        let ops = list(&conn, 10).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].kind, "branch create");
        assert_eq!(ops[1].kind, "commit");
    }
    /// Undo has to move three things together: the head, the log pointer, and the disk.
    /// Each was broken in a different way, and each is asserted here.
    #[test]

    fn undo_moves_the_head_the_log_and_the_disk_together() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Two commits, the second deleting a file.
        crate::repo::tests::commit_files(
            &conn,
            "u1",
            "one",
            &[("keep.txt", "k\n"), ("gone.txt", "g\n")],
        );
        crate::store::set_branch_head(&conn, "main", "u1").unwrap();
        crate::repo::materialise(&conn, &dir, "main").unwrap();
        assert!(dir.join("gone.txt").exists());
        // Recorded at the moment the CLI records: right after the head moved.
        crate::support::ops::record(&conn, "commit", Some("u1"), None).unwrap();

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('u2','two','a',2,'committed','u1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('u2','keep.txt',NULL,NULL)",
            [],
        )
        .unwrap();
        crate::repo::commit_one(&conn, "u2").unwrap();
        // `commit_one` writes the changeset; moving the head is the caller's step, which is
        // what `cmd_changeset_commit` does before recording.
        crate::store::set_branch_head(&conn, "main", "u2").unwrap();
        crate::repo::materialise(&conn, &dir, "main").unwrap();
        assert!(
            !dir.join("keep.txt").exists(),
            "the second commit deletes keep.txt, materialise must remove it"
        );

        crate::support::ops::record(&conn, "commit", Some("u2"), None).unwrap();

        // Undo the second commit: the head goes back and the file comes back.
        undo_with(&conn, &dir, false).unwrap();
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap().as_deref(),
            Some("u1"),
            "undo did not move the head back"
        );
        assert!(
            dir.join("keep.txt").exists(),
            "undo moved the head but left the disk behind"
        );

        // Redo puts it back.
        redo(&conn, &dir).unwrap();
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap().as_deref(),
            Some("u2"),
            "redo did not move the head forward"
        );
        assert!(
            !dir.join("keep.txt").exists(),
            "redo moved the head but the deleted file stayed on disk"
        );

        // A file the repository never tracked is not touched by any of this.
        std::fs::write(dir.join("mine.txt"), "user data\n").unwrap();
        undo_with(&conn, &dir, false).unwrap();
        assert!(
            dir.join("mine.txt").exists(),
            "undo deleted a file it does not own"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_refuses_when_everything_is_already_undone() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undo0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let err = undo_with(&conn, &dir, false).unwrap_err();
        assert!(err.to_string().contains("nothing to undo"), "got: {}", err);
        let err = redo(&conn, &dir).unwrap_err();
        assert!(err.to_string().contains("nothing to redo"), "got: {}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// Undoing the first changeset of a branch leaves an empty branch, and the disk has to
    /// follow it to empty. It did not: every tracked file stayed, and `status` reported them as
    /// new files, which reads as if the undo had done nothing.
    #[test]
    fn undo_to_an_empty_branch_removes_the_files_the_tree_no_longer_names() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undo-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        std::fs::write(dir.join("d").join("b.txt"), "v2\n").unwrap();

        crate::repo::tests::commit_files(
            &conn,
            "c1",
            "one",
            &[("a.txt", "v1\n"), ("d/b.txt", "v2\n")],
        );
        crate::store::set_branch_head(&conn, "main", "c1").unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        record(&conn, "commit", Some("c1"), None).unwrap();

        undo_with(&conn, &dir, false).unwrap();

        assert!(
            !dir.join("a.txt").exists(),
            "a.txt survived an undo to an empty branch"
        );
        assert!(!dir.join("d").join("b.txt").exists(), "d/b.txt survived");
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap(),
            None,
            "the head should be empty"
        );

        // And redo puts both back, which is what makes undo reversible rather than destructive.
        redo(&conn, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "v1\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("d").join("b.txt")).unwrap(),
            "v2\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn undo_reports_failure_when_the_disk_cannot_follow_the_head() {
        // #88: `undo` and `redo` committed the head move, then called `materialise(..).unwrap_or(0)`
        // and reported success - "undid ... (operation N, 0 file(s) written)" - with the head moved
        // and the disk not following. That is exactly the inconsistency the step exists to prevent,
        // announced as a success. The undo cannot be rolled back at that point, so the honest answer
        // is an error that says the log moved and the tree did not.
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-undo-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // A real tree, through the same path the rest of the code uses, so `materialise` has an
        // object to write. Writing `changeset_files` by hand leaves `file_versions` empty, the tree
        // is then empty, and `materialise` returns 0 legitimately - which is what the first version
        // of this test measured.
        std::fs::write(dir.join("blocked.txt"), "one\n").unwrap();
        crate::repo::create_changeset(&conn, &dir, "first", "t").unwrap();
        let id: String = conn
            .query_row("SELECT id FROM changesets LIMIT 1", [], |r| r.get(0))
            .unwrap();
        crate::repo::commit_one(&conn, &id).unwrap();
        record(&conn, "commit", Some(&id), None).unwrap();

        // A directory where the file must be written makes the write fail.
        std::fs::remove_file(dir.join("blocked.txt")).unwrap();
        std::fs::create_dir_all(dir.join("blocked.txt")).unwrap();

        // The undo now has work: the head is on `cs1`, and undoing it puts the branch back to empty,
        // which means `materialise` must remove `blocked.txt` - and cannot, because a directory is
        // in its place. Removing a file that is not a file is not an error in `materialise`, so make
        // the write fail instead: a second commit that ADDS a file, whose path is the directory.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','m','a',2,'committed',?1,'main')",
            rusqlite::params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs2','blocked.txt', NULL, 'h-blocked')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_versions(path, changeset_id, hash, created_at, version)
             VALUES('blocked.txt','cs2','h-blocked',2,2)",
            [],
        )
        .unwrap();
        conn.execute("UPDATE branches SET head = 'cs2' WHERE name = 'main'", [])
            .unwrap();
        record(&conn, "commit", Some("cs2"), None).unwrap();

        match undo_with(&conn, &dir, false) {
            Ok(msg) => panic!("the disk could not follow the head, yet undo reported: {msg}"),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("working tree could not be brought back"),
                    "the error must say the tree did not follow, got: {msg}"
                );
                assert!(
                    msg.contains("undone in the log"),
                    "and that the head did move, or the reader will retry the wrong thing: {msg}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn two_records_at_once_do_not_fork_the_chain() {
        // #86: `record` captured, read MAX(id) and inserted as three separate statements, so two
        // concurrent records could read the same parent and both insert under it. The chain `undo`
        // walks by id order then has a fork, and undo order stops being the order things happened.
        //
        // The check: record from many threads against one file-backed store (a shared cache would
        // serialise in memory and hide the race), then assert the operations form one chain - one
        // root, every other row pointing at an id that exists, and no two rows sharing a parent.
        let dir = std::env::temp_dir().join(format!("gesta-ops-chain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            crate::store::init_schema(&conn).unwrap();
        }

        let threads = 8;
        let mut handles = Vec::new();
        for t in 0..threads {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.busy_timeout(std::time::Duration::from_secs(20))
                    .unwrap();
                for i in 0..5 {
                    record(&conn, "commit", Some(&format!("cs-{t}-{i}")), None).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let conn = rusqlite::Connection::open(&path).unwrap();
        let roots: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM operations WHERE parent_op IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(roots, 1, "one chain has one root, found {roots}");

        // No two operations may share a parent: that is the fork.
        let shared: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (
                   SELECT parent_op FROM operations
                   WHERE parent_op IS NOT NULL
                   GROUP BY parent_op HAVING COUNT(*) > 1)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            shared, 0,
            "{shared} parent(s) have more than one child: the chain forked"
        );

        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM operations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, threads * 5, "every record must land");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_branch_name_with_a_tab_survives_a_snapshot_round_trip() {
        // #89: `encode` wrote names raw into a tab-separated, line-based text, and `decode` dropped
        // any line it could not read. `restore` deletes every branch the snapshot does not name, so a
        // branch named with a tab was deleted by the undo the user asked for to get their work back.
        //
        // A tab is reachable: `gesta branch create $'a\tb'` passes the name through unvalidated.
        let conn = mem_db();
        let awkward = "topic\twith\ttabs";
        // `mem_db` seeds `main`; the awkward name is the only one this test adds.
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, 1, NULL)",
            params![awkward],
        )
        .unwrap();

        let snap = RepoSnapshot::capture(&conn).unwrap();
        let text = snap.encode();
        assert!(
            !text.contains(awkward),
            "the raw name must not appear in the encoding, or a tab is a field separator again:\n{text}"
        );

        let back = RepoSnapshot::decode(&text).unwrap();
        let names: Vec<&str> = back.branches.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(
            names.contains(&awkward),
            "the branch must survive the round trip, decoded names were {names:?}"
        );

        // And through `restore`: the branch must still exist afterwards, not be deleted as unknown.
        back.restore(&conn).unwrap();
        let still: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM branches WHERE name = ?1",
                params![awkward],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            still, 1,
            "restore deleted the branch it could not decode; that is #89 exactly"
        );
    }

    #[test]
    fn a_snapshot_line_that_cannot_be_read_is_refused_not_skipped() {
        // The other half of #89: skipping the line is what turned a parse problem into a deletion.
        let text = "V2\nB\tmain\nR\tbroken-line-with-no-field-separator\n";
        let err = match RepoSnapshot::decode(text) {
            Ok(_) => panic!("a line with no field separator must not decode"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("cannot read"),
            "a line the format cannot read must be an error, got: {err}"
        );

        let no_branch = match RepoSnapshot::decode("V2\nR\tmain\t-\n") {
            Ok(_) => panic!("a snapshot with no current branch must not decode"),
            Err(e) => e,
        };
        assert!(
            no_branch.to_string().contains("no current-branch line"),
            "a snapshot with no current branch must not default to one, got: {no_branch}"
        );
    }
    #[test]
    fn redo_replays_the_oldest_undo_first() {
        // #272: `redo` took `ORDER BY id DESC`, so after two undos it replayed the LAST undone
        // operation instead of the first. Undo marks rows in descending order (5, then 4), so the
        // oldest undone row is the undo the user most recently performed: redo is a stack. With DESC
        // the first redo jumped the head straight past the still-undone row, and `log` and the branch
        // disagreed.
        let d = std::env::temp_dir().join(format!("gesta-redo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        // Three commits, each followed by an operation record that names the changeset - exactly what
        // the CLI writes. `commit_one` on its own records nothing, and the target matters: replaying
        // the last undone operation uses it to move the head, because there is no later effective row
        // whose snapshot describes what that operation produced.
        let mut heads = Vec::new();
        for i in 1..=3 {
            std::fs::write(d.join("f.txt"), format!("rev{i}\n")).unwrap();
            let cs = crate::repo::create_changeset(&conn, &d, &format!("c{i}"), "alice")
                .unwrap()
                .expect("a written file is something to snapshot");
            crate::repo::commit_one(&conn, &cs.id).unwrap();
            crate::support::ops::record(&conn, "commit", Some(&cs.id), None).unwrap();
            heads.push(cs.id);
        }

        // Undo twice: pops op3 then op2, leaving the head at the first commit.
        crate::support::ops::undo_with(&conn, &d, false).unwrap();
        crate::support::ops::undo_with(&conn, &d, false).unwrap();
        let after_undo = crate::store::branch_head(&conn, "main").unwrap().unwrap();
        assert_eq!(after_undo, heads[0], "two undos leave the first commit");

        // One redo must replay op2 - the older undone row - not op3.
        crate::support::ops::redo(&conn, &d).unwrap();
        let after_one = crate::store::branch_head(&conn, "main").unwrap().unwrap();
        assert_eq!(
            after_one, heads[1],
            "the first redo replays the undo the user performed most recently, which is op2"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("f.txt")).unwrap(),
            "rev2\n",
            "and the disk follows it"
        );

        // The second redo reaches the newest commit.
        crate::support::ops::redo(&conn, &d).unwrap();
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap().unwrap(),
            heads[2],
            "the second redo replays op3"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_snapshot_carries_the_tag_message_and_the_branch_origin() {
        // #291: `capture` read only (name, changeset) for tags and (name, head) for branches, and
        // `restore` wrote NULL for the two columns it did not carry. One undo therefore erased every
        // tag's message and every branch's origin for good.
        let d = std::env::temp_dir().join(format!("gesta-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch)
             VALUES('main', NULL, 0, NULL), ('dev', NULL, 0, 'main')",
            [],
        )
        .unwrap();
        // The tag must name a changeset that exists: `restore` refuses a snapshot whose refs point
        // at reclaimed history, which is what a dangling tag is.
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status)
             VALUES('cs1', 'base', 't', 0, 'committed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tags(name, changeset_id, message, created_at) VALUES('v1.0', 'cs1', 'release one', 0)",
            [],
        )
        .unwrap();

        let snap = RepoSnapshot::capture(&conn).unwrap();
        // Wipe both pieces of metadata, then put the snapshot back.
        conn.execute("DELETE FROM tags", []).unwrap();
        conn.execute("DELETE FROM branches", []).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        snap.restore(&conn).unwrap();

        let message: Option<String> = conn
            .query_row("SELECT message FROM tags WHERE name = 'v1.0'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            message.as_deref(),
            Some("release one"),
            "the tag message must survive the round trip"
        );

        let from: Option<String> = conn
            .query_row(
                "SELECT from_branch FROM branches WHERE name = 'dev'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            from.as_deref(),
            Some("main"),
            "the branch origin must survive the round trip"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reflog_reports_what_a_ref_moved_from() {
        // The first version of this printed the new value in both columns, so a commit read as
        // "csA -> csA": a reflog claiming nothing moved, which is the one thing it exists to deny.
        //
        // The snapshot is the state AFTER its operation, so "old" is the position the NEXT OLDER
        // snapshot records. This test pins that subtraction, because getting it backwards still
        // produces plausible-looking hex and no error.
        let db = mem_db();
        let snap = |branches: &[(&str, Option<&str>)]| {
            let mut s = RepoSnapshot {
                branches: branches
                    .iter()
                    .map(|(n, h)| (n.to_string(), h.map(|x| x.to_string()), None))
                    .collect(),
                current_branch: "main".to_string(),
                tags: Vec::new(),
                sparse_patterns: None,
            };
            s.branches.sort();
            s.encode()
        };
        // Two operations: base sets main to csA, then a commit moves it to csB.
        db.execute(
            "INSERT INTO operations(parent_op, kind, target, detail, snapshot, created_at)
             VALUES(NULL, 'commit', 'csA', NULL, ?1, 1)",
            params![snap(&[("main", Some("csA"))])],
        )
        .unwrap();
        db.execute(
            "INSERT INTO operations(parent_op, kind, target, detail, snapshot, created_at)
             VALUES(NULL, 'commit', 'csB', NULL, ?1, 2)",
            params![snap(&[("main", Some("csB"))])],
        )
        .unwrap();

        let entries = reflog(&db, 10).unwrap();
        let main: Vec<&ReflogEntry> = entries.iter().filter(|e| e.ref_name == "main").collect();
        assert_eq!(
            main.len(),
            2,
            "one entry per operation for the ref it touched"
        );
        // Newest first.
        assert_eq!(
            main[0].position.as_deref(),
            Some("csB"),
            "newest row is the latest head"
        );
        assert_eq!(
            main[0].previous.as_deref(),
            Some("csA"),
            "a commit must report the head it moved from, not itself"
        );
        assert_eq!(
            main[1].position.as_deref(),
            Some("csA"),
            "the oldest row is where the branch started"
        );
        assert_eq!(
            main[1].previous, None,
            "there is nothing before the first operation"
        );
    }

    #[test]
    fn a_v2_snapshot_without_the_new_columns_still_decodes() {
        // Snapshots written before #291 have three fields on a branch line and two on a tag line, and
        // a binary rolled back to an older build must not find its own log unreadable.
        let v2 = "V2\nB\tmain\nR\tdev\tcs1\t-\nT\tv1.0\tcs1\n";
        let snap = RepoSnapshot::decode(v2).unwrap();
        assert_eq!(
            snap.branches,
            vec![("dev".to_string(), Some("cs1".to_string()), None)]
        );
        assert_eq!(
            snap.tags,
            vec![("v1.0".to_string(), "cs1".to_string(), None)]
        );
    }
}
