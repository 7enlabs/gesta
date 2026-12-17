use super::*;

use rustc_hash::FxHashMap;

/// Diff two changesets (or a changeset against its first parent).
pub fn changeset_diff(conn: &Connection, id: &str) -> ZResult<Vec<FileDiff>> {
    let parent: Option<String> = conn
        .query_row(
            "SELECT parent FROM changesets WHERE id = ?1",
            params![id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();

    let files: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, old_hash, new_hash FROM changeset_files
             WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt
            .query_map(params![id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mut out = Vec::new();
    for (path, _old, new) in files {
        let old_text = match &parent {
            Some(p) => match hash_at_point(conn, &path, p)? {
                Some(h) => get_object(conn, &h)?,
                None => String::new(),
            },
            None => String::new(),
        };
        let new_text = match new {
            Some(h) => get_object(conn, &h)?,
            None => String::new(),
        };
        let hunks = diff_hunks(&old_text, &new_text);
        let a: Vec<&str> = old_text.lines().collect();
        let b: Vec<&str> = new_text.lines().collect();
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for h in hunks {
            for l in &a[h.old_start..h.old_start + h.old_len] {
                removed.push(l.to_string());
            }
            for l in &b[h.new_start..h.new_start + h.new_len] {
                added.push(l.to_string());
            }
        }
        out.push((path, removed, added));
    }
    Ok(out)
}

/// The chain of trees a branch names, newest first, stopping where the view's recursion stops.
///
/// `None` when the branch names no tree at all. The walk follows `tree_nodes.parent` only while the
/// node is unfolded, which is the same condition the view's recursive term uses, and it caps at 256
/// for the same reason: a cycle in a damaged store must end.
pub(crate) fn tree_chain(conn: &Connection, branch: &str) -> ZResult<Option<Vec<String>>> {
    let head: Option<String> = conn
        .query_row(
            "SELECT tree_id FROM branches WHERE name = ?1",
            params![branch],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(mut cur) = head else {
        return Ok(None);
    };
    let mut out = Vec::new();
    loop {
        if out.len() >= 256 {
            break;
        }
        out.push(cur.clone());
        let next: Option<(Option<String>, i64)> = conn
            .query_row(
                "SELECT parent, folded FROM tree_nodes WHERE tree_id = ?1",
                params![&cur],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match next {
            Some((Some(parent), 0)) => cur = parent,
            _ => break,
        }
    }
    Ok(Some(out))
}

/// One tree's rows: a path and the hash it names, or `None` for a path the tree records as deleted.
type TreeRows = Vec<(String, Option<String>)>;

/// Every path in one tree with its hash, or `None` when the tree holds no rows in either table.
///
/// The hash is `None` for a deletion: the store records a removed path as a `tree_delta` row whose
/// `hash_id` is null, and the view lets that row win the ranking and then drops it. Keeping the null
/// here is what makes a merge able to drop the path instead of falling through to an older tree that
/// still has it.
fn read_tree_rows(conn: &Connection, tid: &str) -> ZResult<Option<TreeRows>> {
    fn read(conn: &Connection, table: &str, tid: &str) -> ZResult<TreeRows> {
        // The table name comes from the two constants at the call sites and never from a caller.
        let sql = format!(
            "SELECT d.path, COALESCE(o.hash, t.hash, g.hash)
               FROM {table} d
               LEFT JOIN objects o ON o.id = d.hash_id
               LEFT JOIN object_tombstones t ON t.id = d.hash_id
               LEFT JOIN dangling_names g ON g.entry_id = -d.hash_id
              WHERE d.tree_id = ?1
              ORDER BY d.path"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut out = Vec::new();
        let rows = stmt.query_map(params![tid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
    // A folded tree keeps its flat rows in `tree_entries`, but the fold leaves the last overlay's
    // rows in `tree_delta` beside them. Both contribute, the overlay winning on a shared path, the
    // same answer the view's UNION ALL and depth ranking give. Reading only one table loses the
    // whole flat tree when a single overlay row is present.
    let delta = read(conn, "tree_delta", tid)?;
    let entries = read(conn, "tree_entries", tid)?;
    if delta.is_empty() && entries.is_empty() {
        return Ok(None);
    }
    if delta.is_empty() {
        return Ok(Some(entries));
    }
    if entries.is_empty() {
        return Ok(Some(delta));
    }
    let mut out = Vec::with_capacity(entries.len() + delta.len());
    let mut d = delta.into_iter().peekable();
    let mut e = entries.into_iter().peekable();
    while let (Some(a), Some(b)) = (d.peek(), e.peek()) {
        let ord = a.0.cmp(&b.0);
        match ord {
            std::cmp::Ordering::Less => {
                if let Some(row) = d.next() {
                    out.push(row);
                }
            }
            std::cmp::Ordering::Greater => {
                if let Some(row) = e.next() {
                    out.push(row);
                }
            }
            std::cmp::Ordering::Equal => {
                if let Some(row) = d.next() {
                    out.push(row);
                }
                e.next();
            }
        }
    }
    out.extend(d);
    out.extend(e);
    Ok(Some(out))
}

/// Merge one tree per depth into the answer, newest tree winning.
///
/// The view does this with `ROW_NUMBER() OVER (PARTITION BY branch, path ORDER BY depth)`, which sorts
/// every candidate row and ranks it. The lists are already sorted by path and already in depth order,
/// so the same answer costs one pass: take the smallest current path, let the shallowest tree that has
/// it decide, and skip the path when that tree says it was deleted.
fn merge_chain(lists: Vec<TreeRows>) -> Vec<(String, String)> {
    // One tree is the common shape (a branch whose head tree is unfolded all the way down), and the
    // loop below copies every path and hash a second time to produce the answer. `read_tree_rows`
    // already returns that answer sorted, so move it instead of rebuilding it: 100,000 paths and
    // 100,000 hashes allocated once rather than twice.
    if lists.len() == 1 {
        let Some(mut rows) = lists.into_iter().next() else {
            return Vec::new();
        };
        if rows.iter().all(|r| r.1.is_some()) {
            return rows
                .into_iter()
                .map(|(p, h)| (p, h.unwrap_or_default()))
                .collect();
        }
        // A deletion in the only tree still has to drop the path.
        let mut out = Vec::with_capacity(rows.len());
        for (p, h) in rows.drain(..) {
            if let Some(h) = h {
                out.push((p, h));
            }
        }
        return out;
    }
    let n = lists.len();
    let mut idx = vec![0usize; n];
    let mut out: Vec<(String, String)> =
        Vec::with_capacity(lists.iter().map(|l| l.len()).sum::<usize>());
    loop {
        let mut minp: Option<&str> = None;
        for (k, list) in lists.iter().enumerate() {
            if let Some(row) = list.get(idx[k]) {
                minp = Some(match minp {
                    Some(m) if m <= row.0.as_str() => m,
                    _ => row.0.as_str(),
                });
            }
        }
        let Some(path) = minp else { break };
        let mut winner: Option<&Option<String>> = None;
        for (k, list) in lists.iter().enumerate() {
            if let Some(row) = list.get(idx[k]) {
                if row.0 == path {
                    if winner.is_none() {
                        winner = Some(&row.1);
                    }
                    idx[k] += 1;
                }
            }
        }
        if let Some(Some(hash)) = winner {
            out.push((path.to_string(), hash.clone()));
        }
    }
    out
}

/// Same data as `committed_tree` but returned as a vector sorted by path, for merge-join comparison.
/// Avoids building a HashMap and 100k lookups; the scan result is already sorted by path.
pub fn committed_tree_sorted(conn: &Connection, branch: &str) -> ZResult<Vec<(String, String)>> {
    // The common case first, without the view.
    //
    // `branch_tree` resolves a branch's tree by walking the chain, de-duplicating with
    // `ROW_NUMBER() OVER (PARTITION BY branch, path ORDER BY depth)` and sorting the result. On a
    // 100,000-file tree that is 148 ms measured in `sqlite3`, against 48 ms for the same rows read
    // from one tree. The chain is read shallowest first and merged in one pass, newest tree winning
    // and a tombstone dropping the path, which is the same answer the ranking gives.
    //
    // A chain longer than 32 links falls through to the view: a linear scan per emitted path is
    // fine at eight links and wasteful at a hundred, and a store in that shape is rare enough that
    // the view's cost is the safer of the two.
    if let Some(chain) = tree_chain(conn, branch)? {
        if !chain.is_empty() && chain.len() <= 32 {
            let mut lists = Vec::with_capacity(chain.len());
            let mut complete = true;
            for tid in &chain {
                match read_tree_rows(conn, tid)? {
                    Some(rows) => lists.push(rows),
                    None => {
                        // A tree with no rows in either table is a shape this merge does not know;
                        // let the view answer rather than guess.
                        complete = false;
                        break;
                    }
                }
            }
            if complete {
                let merged = merge_chain(lists);
                if !merged.is_empty() {
                    return Ok(merged);
                }
            }
        }
    }
    let mut stmt =
        conn.prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1 ORDER BY path")?;
    let rows = stmt.query_map(params![branch], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }

    if out.is_empty() {
        if let Some(head) = branch_head(conn, branch)? {
            // Fill the immutable tree this branch names, once. Writing one row per path through the
            // view trigger was the 10.4 s branch create; the tree is a value now and this costs one
            // insert per path on the first read only.
            crate::store::refresh_branch_tree(conn, branch)?;
            let _ = head;
            let mut stmt =
                conn.prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1 ORDER BY path")?;
            let rows = stmt.query_map(params![branch], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        }
    }
    Ok(out)
}

/// A committed tree, either as the rows the view used to answer or as the packed blob.
///
/// The reader only walks it in path order and compares strings, so the blob is the shape it wants;
/// the owned variant stays for stores that have not written a blob yet and for callers that need
/// the rows back.
pub enum TreeView {
    Owned(Vec<(String, String)>),
    Packed(crate::store::treepack::PackedTree),
}

impl TreeView {
    pub fn len(&self) -> usize {
        match self {
            TreeView::Owned(rows) => rows.len(),
            TreeView::Packed(tree) => tree.len(),
        }
    }

    pub fn path(&self, i: usize) -> &str {
        match self {
            TreeView::Owned(rows) => &rows[i].0,
            TreeView::Packed(tree) => tree.path(i),
        }
    }

    pub fn hash(&self, i: usize) -> &str {
        match self {
            TreeView::Owned(rows) => &rows[i].1,
            TreeView::Packed(tree) => tree.hash(i),
        }
    }
}

/// The committed tree of `branch`, packed when the store holds a blob for it.
///
/// The blob is keyed by the tree value's name, which changes whenever the tree does, so there is
/// nothing to invalidate: a stale blob is not possible, only an absent one. The first read after a
/// new tree is committed therefore pays for building the blob (one encode of rows already in
/// memory, one insert), and every read after that is a buffer copy.
pub fn committed_tree_view(conn: &Connection, branch: &str) -> ZResult<TreeView> {
    let t0 = std::time::Instant::now();
    let packed = packed_tree_for(conn, branch)?;
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] tree pack {} ms, {} rows, packed={}",
            t0.elapsed().as_millis(),
            packed.as_ref().map(|t| t.len()).unwrap_or(0),
            packed.is_some()
        );
    }
    if let Some(tree) = packed {
        return Ok(TreeView::Packed(tree));
    }
    let rows = committed_tree_sorted(conn, branch)?;
    if rows.len() >= crate::store::treepack::MIN_ROWS {
        // Best effort: on a read-only database, or one where another process just wrote the same
        // tree, the answer is already correct without the blob.
        let _ = store_tree_pack(conn, branch, &rows);
    }
    Ok(TreeView::Owned(rows))
}

fn branch_tree_id(conn: &Connection, branch: &str) -> ZResult<Option<String>> {
    match conn.query_row(
        "SELECT tree_id FROM branches WHERE name = ?1",
        params![branch],
        |r| r.get::<_, Option<String>>(0),
    ) {
        Ok(id) => Ok(id),
        // A store too old to have the column, or no such branch: no blob either way.
        Err(_) => Ok(None),
    }
}

fn packed_tree_for(
    conn: &Connection,
    branch: &str,
) -> ZResult<Option<crate::store::treepack::PackedTree>> {
    let Some(id) = branch_tree_id(conn, branch)? else {
        return Ok(None);
    };
    let t0 = std::time::Instant::now();
    let row: Option<(i64, Vec<u8>)> = match conn
        .query_row(
            "SELECT count, bytes FROM tree_pack WHERE tree_id = ?1",
            params![&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    {
        Ok(row) => row,
        Err(_) => return Ok(None),
    };
    let query_ms = t0.elapsed().as_millis();
    let Some((count, bytes)) = row else {
        return Ok(None);
    };
    let len = bytes.len();
    let t1 = std::time::Instant::now();
    let decoded = crate::store::treepack::PackedTree::decode(bytes);
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] tree pack select {query_ms} ms + decode {} ms, {len} bytes",
            t1.elapsed().as_millis()
        );
    }
    match decoded {
        Some(tree) if tree.len() as i64 == count => Ok(Some(tree)),
        // A blob that does not decode is a blob this build will not use. Drop it so the rows
        // answer and the next read rebuilds it, rather than decoding the same bytes every run.
        _ => {
            let _ = conn.execute("DELETE FROM tree_pack WHERE tree_id = ?1", params![&id]);
            Ok(None)
        }
    }
}

fn store_tree_pack(conn: &Connection, branch: &str, rows: &[(String, String)]) -> ZResult<()> {
    let Some(id) = branch_tree_id(conn, branch)? else {
        if std::env::var_os("GESTA_PROFILE").is_some() {
            eprintln!("[p] tree pack: branch {branch} has no tree id, not packed");
        }
        return Ok(());
    };
    let blob = crate::store::treepack::PackedTree::encode(rows);
    if blob.is_empty() {
        if std::env::var_os("GESTA_PROFILE").is_some() {
            eprintln!("[p] tree pack: rows do not fit the format, not packed");
        }
        return Ok(());
    }
    if let Err(e) = conn.execute(
        "INSERT INTO tree_pack(tree_id, count, bytes) VALUES(?1, ?2, ?3)
         ON CONFLICT(tree_id) DO NOTHING",
        params![&id, rows.len() as i64, blob],
    ) {
        if std::env::var_os("GESTA_PROFILE").is_some() {
            eprintln!("[p] tree pack: insert failed: {e}");
        }
    }
    Ok(())
}

/// Write a committed file back to disk.
pub fn checkout_file(
    conn: &Connection,
    root: &Path,
    rel: &str,
    changeset: Option<&str>,
) -> ZResult<usize> {
    let hash = match changeset {
        Some(cs) => hash_at_point(conn, rel, cs)?.ok_or_else(|| {
            crate::error::Error::not_found(format!("{} not tracked as of changeset {}", rel, cs))
        })?,
        None => {
            let branch = current_branch(conn)?;
            latest_hash(conn, rel, &branch)?.ok_or_else(|| {
                crate::error::Error::not_found(format!("no committed version of {}", rel))
            })?
        }
    };

    let content = crate::store::get_object_bytes(conn, &hash)?;
    // The same decision every other writer makes. A checkout that ignores `eol` writes a file the
    // next scan immediately reports as modified, which reads as if the checkout failed.
    let attrs = crate::support::attributes::Rules::load(root);
    let content = crate::support::attributes::plan_for(&attrs, rel).checked_out(&content);
    let len = content.len();
    safe_write::write_safe(root, rel, &content)?;
    Ok(len)
}

/// The full file tree as of `changeset`: for every path reachable from it, the
/// content decided by the most recent changeset that touched it. A path whose
/// last touch was a deletion is absent from the result.
///
/// `changeset_files` is the authority here, not `file_versions`: it records the
/// new hash of every touch, including deletions as `new_hash IS NULL`, so one
/// ranked scan answers the whole tree.
/// Every path on `branch` with its committed hash, in one query.
pub fn committed_tree(conn: &Connection, branch: &str) -> ZResult<FxHashMap<String, String>> {
    // Read the maintained table. Rebuilding from the whole history cost about
    // 2 ms on a 2000 file repository, on every `status` and every `diff`.
    //
    // Sized from the table's own count. Growing a hundred thousand entries by doubling rehashes every
    // string it already holds, and this map is built on every status and every diff.
    // One query, not two. The `COUNT` used to size the map ran the recursive view a second time on
    // every status and every diff, which measured as 2.5x to 2.7x git against the 2.5x ceiling the
    // watcher check pins. A map that grows by doubling costs one rehash and is cheaper than a second
    // pass over the tree.
    let mut out: FxHashMap<String, String> = FxHashMap::default();
    // A tree with no parent behind it reads its own rows directly, without the recursive view.
    //
    // The common case is exactly this: a branch whose tree is one link, either folded or the first
    // commit. The view is correct for every shape, but it walks a chain and ranks rows, and on the
    // watcher fixture that measured 2.5x to 2.7x git against a 2.5x ceiling. Reading the branch's own
    // rows with no window function is 48 ms on a 1,000-file tree where the view took 59.
    let direct: Option<String> = conn
        .query_row(
            "SELECT b.tree_id FROM branches b
             LEFT JOIN tree_nodes n ON n.tree_id = b.tree_id
             WHERE b.name = ?1 AND (n.parent IS NULL OR b.tree_id IS NULL OR n.folded = 1)
             LIMIT 1",
            params![branch],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(tree) = &direct {
        let mut stmt = conn.prepare(
            "SELECT e.path, COALESCE(o.hash, t.hash, g.hash) FROM tree_entries e
             LEFT JOIN objects o ON o.id = e.hash_id
             LEFT JOIN object_tombstones t ON t.id = e.hash_id
             LEFT JOIN dangling_names g ON g.entry_id = -e.hash_id
             WHERE e.tree_id = ?1
             UNION ALL
             SELECT d.path, COALESCE(o.hash, t.hash, g.hash) FROM tree_delta d
             LEFT JOIN objects o ON o.id = d.hash_id
             LEFT JOIN object_tombstones t ON t.id = d.hash_id
             LEFT JOIN dangling_names g ON g.entry_id = -d.hash_id
             WHERE d.tree_id = ?1 AND d.hash_id IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![tree], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for r in rows {
            let (p, h) = r?;
            out.insert(p, h);
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }
    let mut stmt = conn.prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1")?;
    let rows = stmt.query_map(params![branch], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for r in rows {
        let (p, h) = r?;
        out.insert(p, h);
    }

    if out.is_empty() {
        // A repository created before this table existed, or a branch written by
        // an older build. Rebuild once and keep it, so the slow path runs at most
        // one time per branch.
        if branch_head(conn, branch)?.is_some() {
            crate::store::refresh_branch_tree(conn, branch)?;
            let mut stmt = conn.prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1")?;
            let rows = stmt.query_map(params![branch], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (path, hash) = row?;
                out.insert(path, hash);
            }
        }
    }
    Ok(out)
}

/// Write every file of `branch` to disk. Used after a push and after a clone so
/// the working tree never lags behind the branch head.
/// The file `path` names inside `root`, refusing anything that would land outside it.
///
/// The tree entries and bundle paths that reach the writers here arrived from data, and `Path::join`
/// does not sanitise: an absolute value discards the root. A snapshot entry of `/etc/cron.d/x` was
/// written outside the repository with the bundle's content, and the same `root.join(path)` followed
/// by `fs::write` was in `materialise`, `restore_worktree` and the clone's snapshot restore, reached
/// by `pull` and `clone` after a remote chose the paths.
pub(super) fn target_inside(root: &Path, path: &str) -> ZResult<std::path::PathBuf> {
    if !crate::support::paths::is_repo_relative(path) {
        return Err(bad(format!(
            "a tree entry names {} which is not inside the repository (absolute, or climbing out)",
            path
        )));
    }
    Ok(root.join(path))
}

/// Put one file into the working tree, refusing to climb out of the repository and refusing to write
/// through a symlink.
///
/// The merge, cherry-pick and rebase loops wrote their results with a bare `fs::write(root.join(path))`
/// and neither check (#427). `restore_worktree` had both after #334 and #275, and the two faces are
/// the same defect it fixed:
///
///   (a) writing through a link. If the entry on disk is a symlink - a tracked one, mode 120000, whose
///       content a merge changes - `fs::write` follows it and puts the merged text into the LINK
///       TARGET, outside the repository, instead of replacing the link. A committed link to
///       `/tmp/victim.txt` made a merge write into that file.
///   (b) no path check. `Path::join` does not sanitise: an absolute path discards the root, and `..`
///       climbs. A `changeset_files` row of `../../x` would have written outside the repository.
///
/// One helper rather than the same six lines in four places, because four copies of a guard are how
/// they came to disagree in the first place.
/// Whether the file on disk already holds exactly these bytes.
///
/// The size check is a `stat` and skips the read for the common case of a file that changed. The bytes
/// decide the rest, because an attribute rule can turn stored LF into CRLF: comparing the object hash
/// against the file on disk would refuse to skip a file that is already exactly right.
pub(super) fn already_holds(target: &Path, content: &[u8]) -> bool {
    match fs::metadata(target) {
        Ok(meta) if meta.is_file() && meta.len() == content.len() as u64 => {
            match fs::read(target) {
                Ok(on_disk) => on_disk == content,
                Err(_) => false,
            }
        }
        _ => false,
    }
}

pub(super) fn write_worktree_file(
    root: &Path,
    path: &str,
    mode: Option<&str>,
    content: &[u8],
) -> ZResult<()> {
    let target = target_inside(root, path)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    // A tracked symlink is replaced, never written through. `symlink_metadata` so the check sees the
    // link itself rather than its target.
    let is_link_on_disk = std::fs::symlink_metadata(&target)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if mode == Some("120000") {
        let link_text = String::from_utf8_lossy(content).to_string();
        if let Some(bad_char) = crate::repo::strip_control(&link_text) {
            return Err(bad(format!(
                "refusing to create symlink {:?}: its target {:?} holds a control character, \
                 which no checkout writes",
                path, bad_char
            )));
        }
        if is_link_on_disk || target.exists() {
            std::fs::remove_file(&target)?;
        }
        crate::repo::make_symlink(&link_text, &target)?;
        return Ok(());
    }
    // A path that is a link on disk but a regular file in the merge: remove the entry first, or the
    // write follows the link out of the repository. This is the (a) case when the mode says regular.
    if is_link_on_disk {
        std::fs::remove_file(&target)?;
    } else if already_holds(&target, content) {
        // A three-way merge that settles on the bytes already on disk has nothing to write. Measured
        // on a merging pull of 200 files: `materialise` skipped 199 of them and wrote one, so the
        // work this saves is in the merge path rather than in the checkout.
        return Ok(());
    }
    fs::write(&target, content)?;
    Ok(())
}

/// Record which head the working tree now describes.
///
/// `status` needs this to tell a file the user removed from one that was never on this disk: both are
/// in the branch and missing from the drive, and only the tree the disk was written from says which
/// (#342). Every path that puts files on disk calls this once the writes are done, so a crash partway
/// leaves the previous value rather than claiming a tree that is half written.
pub(crate) fn record_checkout(conn: &Connection, branch: &str) -> ZResult<()> {
    let head = branch_head(conn, branch)?.unwrap_or_default();
    crate::store::set_state(conn, &format!("checkout_head:{branch}"), &head)
}

/// The paths the disk was last written from for `branch`, when a record exists.
///
/// Removal must be based on what this checkout actually held, not on every path ever committed:
/// a path tracked on another branch can be an untracked file here, and deleting it would lose the
/// user's data. `checkout_head` is the record `record_checkout` maintains for exactly this.
pub(super) fn disk_paths(
    conn: &Connection,
    branch: &str,
) -> ZResult<Option<std::collections::HashSet<String>>> {
    let Some(head) = crate::store::get_state(conn, &format!("checkout_head:{branch}"))? else {
        return Ok(None);
    };
    if head.is_empty() {
        return Ok(Some(Default::default()));
    }
    let paths = crate::store::tree_at(conn, &head)?
        .into_iter()
        .map(|(path, _hash)| path)
        .collect();
    Ok(Some(paths))
}

fn materialise_files(
    conn: &Connection,
    root: &Path,
    files: &[(String, String)],
    attrs: &crate::support::attributes::Rules,
) -> ZResult<usize> {
    let mut written = 0usize;
    for (path, hash) in files {
        // Bytes, not text: a binary file is stored raw and is not valid UTF-8, and asking for
        // it as a string refused the whole materialise with a message about encoding.
        let content = crate::store::get_object_bytes(conn, hash)?;
        // The line ending the working tree wants, which is not always the one the object holds.
        let plan = crate::support::attributes::plan_for(attrs, path);
        let content = plan.checked_out(&content);
        let target = target_inside(root, path)?;
        if already_holds(&target, &content) {
            continue;
        }
        safe_write::write_safe(root, path, &content)?;
        written += 1;
    }
    Ok(written)
}

/// Put the branch's tree on disk, and say what happened to the disk.
///
/// Returns `(written, removed)`. The count used to be one number, `files.len()` - the size of the tree
/// - which meant an `undo` that deleted every tracked file reported **"0 file(s) written"**:
///
///     undo   rc 0   "undid commit cs449f34e86606 (operation 1, 0 file(s) written)"
///   files  ['.gesta']      <- a.txt was gone
///
/// Deletion is not a write, so one number could not describe it. Reporting it as zero is how a
/// destructive undo reads like a no-op.
pub fn materialise(conn: &Connection, root: &Path, branch: &str) -> ZResult<(usize, usize)> {
    // An empty branch is a tree with no paths, not a reason to do nothing. Returning early here
    // left every file the repository had tracked sitting on disk after an `undo` moved the head
    // back to the first changeset's parent, and `status` then reported all of them as new files,
    // which reads as if the undo had not happened.
    let files: Vec<(String, String)> = match branch_head(conn, branch)? {
        Some(head) => crate::store::tree_at(conn, &head)?,
        None => Vec::new(),
    };

    // A path that the tree no longer names has to leave the disk, or the working tree keeps
    // a file the head says was deleted. Redo showed this: the head moved forward past a
    // deletion and the file stayed, and `status` then reported it as a new file, which looks
    // like the deletion never happened.
    //
    // Only files the repository knows about are removed. Anything else on disk is the
    // user's, including ignored build output, and deleting it would be far worse than the
    // untidiness this avoids.
    let wanted: HashSet<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    // Prefer the tree the disk was last written from. The fallback is for a store written before
    // `checkout_head` existed; it is broader and can remove an untracked path that another branch
    // once held, so it is not used when the record is present.
    let known: Vec<String> = match disk_paths(conn, branch)? {
        Some(paths) => paths.into_iter().collect(),
        None => {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT path FROM file_versions
                 UNION SELECT DISTINCT path FROM changeset_files",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    let mut removed = 0usize;
    for path in known {
        if wanted.contains(path.as_str()) {
            continue;
        }
        // A path the tree no longer names still came from the tree, so it gets the same rule.
        let Ok(target) = target_inside(root, &path) else {
            continue;
        };
        if crate::support::paths::is_removable_entry(&target) && fs::remove_file(&target).is_ok() {
            removed += 1;
        }
        // An empty directory left behind by the removal is noise, not data.
        if let Some(dir) = target.parent() {
            if dir != root {
                let _ = fs::remove_dir(dir);
            }
        }
    }

    // The rules are read once for the whole write. A checkout that ignores them leaves a Windows
    // tree with LF endings the editor then rewrites, so the next commit touches every line.
    record_checkout(conn, branch)?;

    // How many files actually had to be written. A checkout of a tree that is already on disk writes
    // nothing, which is what makes a `pull` with no new changes cheap; the count is what the callers
    // print, so it has to mean writes rather than tree size.
    let attrs = crate::support::attributes::Rules::load(root);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    let written = if files.len() < 256 || workers <= 1 {
        materialise_files(conn, root, &files, &attrs)?
    } else {
        // Each thread gets its own read-only connection: one SQLite connection is a serial point,
        // and the checkout spent most of its wall time reading objects one at a time. The paths in
        // a tree are disjoint files, so writes do not overlap.
        let chunk = files.len().div_ceil(workers);
        let results: Vec<Result<usize, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = files
                .chunks(chunk)
                .map(|part| {
                    let attrs = &attrs;
                    scope.spawn(move || -> Result<usize, String> {
                        let reader =
                            crate::store::open_db_read_only(root).map_err(|e| e.to_string())?;
                        materialise_files(&reader, root, part, attrs).map_err(|e| e.to_string())
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("checkout worker panicked".to_string()))
                })
                .collect()
        });
        let mut total = 0usize;
        for result in results {
            total += result.map_err(bad)?;
        }
        total
    };
    Ok((written, removed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outside_victim(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = crate::support::scratch::scratch(&format!("gesta-427-root-{tag}")).unwrap();
        let outside = crate::support::scratch::scratch(&format!("gesta-427-out-{tag}")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        (root, outside)
    }

    #[test]
    fn a_merge_result_is_not_written_through_a_symlink() {
        // #427, face (a). The merge loops wrote with a bare `fs::write(root.join(path))`, and
        // `fs::write` follows a link. A tracked symlink to a file outside the repository - the #334
        // shape - made the merged text land in the LINK TARGET instead of replacing the link, which
        // is a write outside the repository chosen by committed content.
        let (root, outside) = outside_victim("link");
        let victim = outside.join("victim.txt");
        std::fs::write(&victim, "original\n").unwrap();
        let link = root.join("link.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&victim, &link).unwrap();

        write_worktree_file(&root, "link.txt", None, b"merged\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "original\n",
            "the merge wrote through the link into a file outside the repository"
        );
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "merged\n");
        assert!(
            !std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the entry must be a regular file now, not the old link"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_path_that_climbs_out_of_the_repository_is_refused() {
        // #427, face (b). `Path::join` does not sanitise, so a `changeset_files` row of `../../x`
        // resolved outside the root and the merge loop wrote it. Validation at changeset creation
        // (#304, #310) is the first line; this is the second.
        let (root, _outside) = outside_victim("climb");
        for path in ["../escape.txt", "../../escape.txt", "/etc/escape.txt"] {
            let err = write_worktree_file(&root, path, None, b"x")
                .expect_err("a path outside the repository must be refused");
            assert!(
                format!("{err}").contains("not inside the repository"),
                "{path} was refused for the wrong reason: {err}"
            );
        }
        assert!(
            !root.join("..").join("escape.txt").exists(),
            "the refused write must not have happened"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tracked_symlink_is_recreated_as_a_link() {
        // Mode 120000 is how a tracked link travels, and the write has to make a link rather than a
        // file holding the target text.
        let (root, _outside) = outside_victim("mode");
        write_worktree_file(&root, "link.txt", Some("120000"), b"somewhere/else").unwrap();
        let meta = std::fs::symlink_metadata(root.join("link.txt")).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "mode 120000 must produce a link"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_removed_by_materialise_and_restore() {
        // A tracked path can be a symlink whose target does not exist. `Path::is_file()` follows the
        // link, so a removal guarded by it answers false and leaves the entry on disk. `undo` then
        // reported the commit undone while `status` still showed the link as new.
        let root = crate::support::scratch::scratch("gesta-dangling-remove").unwrap();
        std::fs::create_dir_all(root.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&root).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        let hash = "a".repeat(64);
        conn.execute(
            "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
             VALUES('link', 1, ?1, 'cs1', 0)",
            rusqlite::params![hash],
        )
        .unwrap();
        let link = root.join("link");

        std::os::unix::fs::symlink("../missing", &link).unwrap();
        let (written, removed) = materialise(&conn, &root, "main").unwrap();
        assert_eq!((written, removed), (0, 1));
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "materialise left the dangling symlink on disk"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
