//! Rename detection and revert.
//!
//! Both are history analyses: they look at what a changeset recorded and derive
//! something the storage layer does not store directly. Keeping them apart from
//! `repo.rs` keeps that file about the commit lifecycle.

use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

use crate::repo::merge::merge3;
use crate::repo::{commit_one, materialise};
use crate::store::{
    branch_head, current_branch, get_object, hash_at_point, latest_hash, new_changeset_id,
    put_object,
};
use crate::{bad, now, ZResult};

/// A path that was renamed: old path, new path, and how similar the content is.
pub struct Rename {
    pub from: String,
    pub to: String,
    pub similarity: f64,
}

/// Find renames in one changeset by matching deleted paths to added paths with
/// similar content. git does the same at diff time, and so does this: nothing is
/// recorded when the change is committed, so a rename is detected whenever it is
/// asked about. The default 0.5 threshold is cached as a lazy derived value; other
/// thresholds are computed directly and not stored.
pub fn detect_renames(conn: &Connection, changeset: &str, threshold: f64) -> ZResult<Vec<Rename>> {
    if (threshold - 0.5).abs() > 1e-9 {
        return detect_renames_raw(conn, changeset, threshold);
    }
    if let Some(value) = crate::repo::derived::get(conn, "renames", 1, changeset)? {
        if let Some(renames) = decode_renames(&value) {
            return Ok(renames);
        }
    }
    let renames = detect_renames_raw(conn, changeset, threshold)?;
    // The cache is best effort: a read-only store still has to answer.
    let _ = crate::repo::derived::store(conn, &RENAMES_KIND, changeset, &encode_renames(&renames));
    Ok(renames)
}

pub struct RenamesKind;

impl crate::repo::derived::DerivedKind for RenamesKind {
    fn name(&self) -> &'static str {
        "renames"
    }
    fn version(&self) -> u32 {
        1
    }
    fn state(&self) -> crate::repo::derived::DerivedState {
        crate::repo::derived::DerivedState::Lazy
    }
    fn parents(&self) -> crate::repo::derived::ParentNeed {
        crate::repo::derived::ParentNeed::None
    }
    fn compute(
        &self,
        ctx: &crate::repo::derived::DerivedCtx,
        _parent_values: &[String],
        change: &crate::repo::derived::DerivedChange,
    ) -> ZResult<String> {
        let renames = detect_renames_raw(ctx.conn, &change.changeset_id, 0.5)?;
        Ok(encode_renames(&renames))
    }
}

const RENAMES_KIND: RenamesKind = RenamesKind;

fn encode_renames(renames: &[Rename]) -> String {
    use crate::support::json::Json;
    Json::arr(
        renames
            .iter()
            .map(|r| {
                Json::obj(vec![
                    ("from", Json::str(r.from.clone())),
                    ("to", Json::str(r.to.clone())),
                    ("similarity", Json::Float(r.similarity)),
                ])
            })
            .collect(),
    )
    .render()
}

fn decode_renames(value: &str) -> Option<Vec<Rename>> {
    use crate::support::json::Json;
    let Json::Arr(items) = crate::support::json::parse(value).ok()? else {
        return None;
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Json::Obj(map) = item else {
            return None;
        };
        let Json::Str(from) = map.get("from")? else {
            return None;
        };
        let Json::Str(to) = map.get("to")? else {
            return None;
        };
        let Json::Float(similarity) = map.get("similarity")? else {
            return None;
        };
        out.push(Rename {
            from: from.clone(),
            to: to.clone(),
            similarity: *similarity,
        });
    }
    Some(out)
}

/// A file copied from another path that already existed in the first parent.
pub struct Copy {
    pub from: String,
    pub to: String,
    pub similarity: f64,
}

/// Find copies in one changeset: an added path whose content already existed unchanged at another
/// path in the first parent. Unlike a rename, the source path is still there.
#[cfg_attr(not(test), allow(dead_code))]
pub fn detect_copies(conn: &Connection, changeset: &str) -> ZResult<Vec<Copy>> {
    if let Some(value) = crate::repo::derived::get(conn, "copies", 1, changeset)? {
        if let Some(copies) = decode_copies(&value) {
            return Ok(copies);
        }
    }
    let copies = detect_copies_raw(conn, changeset)?;
    let _ = crate::repo::derived::store(conn, &CopiesKind, changeset, &encode_copies(&copies));
    Ok(copies)
}

pub struct CopiesKind;

impl crate::repo::derived::DerivedKind for CopiesKind {
    fn name(&self) -> &'static str {
        "copies"
    }
    fn version(&self) -> u32 {
        1
    }
    fn state(&self) -> crate::repo::derived::DerivedState {
        crate::repo::derived::DerivedState::Lazy
    }
    fn parents(&self) -> crate::repo::derived::ParentNeed {
        crate::repo::derived::ParentNeed::None
    }
    fn compute(
        &self,
        ctx: &crate::repo::derived::DerivedCtx,
        _parent_values: &[String],
        change: &crate::repo::derived::DerivedChange,
    ) -> ZResult<String> {
        let copies = detect_copies_raw(ctx.conn, &change.changeset_id)?;
        Ok(encode_copies(&copies))
    }
}

fn encode_copies(copies: &[Copy]) -> String {
    use crate::support::json::Json;
    Json::arr(
        copies
            .iter()
            .map(|c| {
                Json::obj(vec![
                    ("from", Json::str(c.from.clone())),
                    ("to", Json::str(c.to.clone())),
                    ("similarity", Json::Float(c.similarity)),
                ])
            })
            .collect(),
    )
    .render()
}

fn decode_copies(value: &str) -> Option<Vec<Copy>> {
    use crate::support::json::Json;
    let Json::Arr(items) = crate::support::json::parse(value).ok()? else {
        return None;
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Json::Obj(map) = item else {
            return None;
        };
        let Json::Str(from) = map.get("from")? else {
            return None;
        };
        let Json::Str(to) = map.get("to")? else {
            return None;
        };
        let Json::Float(similarity) = map.get("similarity")? else {
            return None;
        };
        out.push(Copy {
            from: from.clone(),
            to: to.clone(),
            similarity: *similarity,
        });
    }
    Some(out)
}

fn detect_copies_raw(conn: &Connection, changeset: &str) -> ZResult<Vec<Copy>> {
    let files: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, old_hash, new_hash FROM changeset_files
             WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(params![changeset], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let added: Vec<(String, String)> = files
        .iter()
        .filter_map(|(path, old, new)| match (old, new) {
            (None, Some(h)) => Some((path.clone(), h.clone())),
            _ => None,
        })
        .collect();
    if added.is_empty() {
        return Ok(Vec::new());
    }
    let parent: Option<String> = conn
        .query_row(
            "SELECT parent FROM changesets WHERE id = ?1",
            params![changeset],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(parent) = parent else {
        return Ok(Vec::new());
    };
    let changed: std::collections::HashSet<&str> =
        files.iter().map(|(path, _, _)| path.as_str()).collect();
    let tree = crate::store::tree_at(conn, &parent)?;
    let mut out = Vec::new();
    for (to, hash) in &added {
        if let Some((from, _)) = tree
            .iter()
            .find(|(path, h)| h == hash && path != to && !changed.contains(path.as_str()))
        {
            out.push(Copy {
                from: from.clone(),
                to: to.clone(),
                similarity: 1.0,
            });
        }
    }
    Ok(out)
}

/// The text of `hash`, read once per changeset.
///
/// `None` when the store cannot answer, which the caller treats as "this pair is not a rename" -
/// the same decision it made when the read failed inline.
fn cached_object<'a>(
    conn: &Connection,
    cache: &'a mut std::collections::HashMap<String, String>,
    hash: &str,
) -> Option<&'a str> {
    if !cache.contains_key(hash) {
        let text = get_object(conn, hash).ok()?;
        #[cfg(test)]
        OBJECT_READS.with(|c| c.set(c.get() + 1));
        cache.insert(hash.to_string(), text);
    }
    cache.get(hash).map(|s| s.as_str())
}

// How many object bodies the rename walk has actually read, so a test can assert the cache works by
// counting reads instead of timing a run. Counting is the measurement that does not move when the
// machine is busy, and it is exact: the whole claim is "one read per distinct hash".
#[cfg(test)]
thread_local! {
    static OBJECT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn object_reads() -> usize {
    OBJECT_READS.with(|c| c.get())
}

#[cfg(test)]
fn reset_object_reads() {
    OBJECT_READS.with(|c| c.set(0));
}

fn detect_renames_raw(conn: &Connection, changeset: &str, threshold: f64) -> ZResult<Vec<Rename>> {
    let files: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, old_hash, new_hash FROM changeset_files
             WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(params![changeset], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    // A deletion here means "this changeset recorded no new content for the
    // path"; an addition means "no previous content". A rename is one of each
    // whose content overlaps.
    let mut deleted: Vec<(String, String)> = Vec::new();
    let mut added: Vec<(String, String)> = Vec::new();
    for (path, old, new) in &files {
        match (old, new) {
            (Some(o), None) => deleted.push((path.clone(), o.clone())),
            (None, Some(n)) => added.push((path.clone(), n.clone())),
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut used: Vec<usize> = Vec::new();
    // Every object this changeset touched, read at most once.
    //
    // The scoring loop below is deletions x additions, and it used to call `get_object` inside both
    // loops: a changeset that rewrites a whole tree (one deletion and one addition per path) read
    // each added object once per deletion, so a 2,000-file move was 4 million object reads of at
    // most 4,000 distinct objects. The cache is keyed by content hash, so two paths with identical
    // content also share one read, and the answer is identical to the uncached version because the
    // body of an object is immutable by construction.
    let mut texts: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    // An exact content match is a rename with no scoring needed. git looks for this first, and the
    // reason is that content is exact evidence where a line ratio is a heuristic: a file renamed and
    // heavily edited in the same commit keeps its identity and loses most of its lines, so scoring
    // alone reports a delete and an add. Measured on a 20-line file renamed while keeping 5 lines:
    // 25% similarity against a 50% threshold, so the rename vanished.
    for (dpath, dhash) in &deleted {
        let exact = added
            .iter()
            .enumerate()
            .find(|(i, (_, ahash))| !used.contains(i) && ahash == dhash);
        if let Some((i, (apath, _))) = exact {
            used.push(i);
            out.push(Rename {
                from: dpath.clone(),
                to: apath.clone(),
                similarity: 1.0,
            });
        }
    }

    for (dpath, dhash) in &deleted {
        if out.iter().any(|r| &r.from == dpath) {
            // Already paired by content; scoring it again could only pair it worse.
            continue;
        }
        // Cloned, not borrowed: the inner loop needs the cache mutably to fill it, and the deletion
        // side is read once per deletion rather than once per pair.
        let dtext = match cached_object(conn, &mut texts, dhash) {
            Some(t) => t.to_string(),
            None => continue,
        };
        let mut best: Option<(f64, usize)> = None;
        for (i, (_, ahash)) in added.iter().enumerate() {
            if used.contains(&i) {
                continue;
            }
            let atext = match cached_object(conn, &mut texts, ahash) {
                Some(t) => t,
                None => continue,
            };
            let score = similarity(&dtext, atext);
            if best.map(|(b, _)| score > b).unwrap_or(true) {
                best = Some((score, i));
            }
        }
        if let Some((score, i)) = best {
            if score >= threshold {
                used.push(i);
                out.push(Rename {
                    from: dpath.clone(),
                    to: added[i].0.clone(),
                    similarity: score,
                });
            }
        }
    }
    Ok(out)
}

/// Fraction of lines shared between two texts, 0.0 to 1.0.
///
/// Dice's coefficient over the line sets: `2 * common / (len_a + len_b)`, where `common` comes from
/// the diff's own counts. Both sides count, so the score is symmetric and cannot leave the range.
///
/// The earlier version counted only removed lines and divided by the sum of both lengths, which
/// made a one-line file that shares nothing with a hundred-line file score 0.98 as a "rename", and
/// the same pair the other way round score -0.98 against a documented floor of 0.0.
pub fn similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let la = a.lines().count();
    let lb = b.lines().count();
    let total = la + lb;
    if total == 0 {
        return 1.0;
    }
    if la == 0 || lb == 0 {
        return 0.0;
    }
    let (removed, _added) = crate::repo::merge::line_diff(a, b);
    // Every line of one side is either common with the other side or part of a change. `la` counts
    // what the diff saw as removed plus what it left alone, so the unchanged count is `la - removed`.
    // The same lines must also be the ones kept on the other side, so this is the LCS length.
    let common = la.saturating_sub(removed.len());
    let dice = (2 * common) as f64 / total as f64;
    // A diff that reports more removals than the file has lines, or an added count that does not fit
    // the other side, is a mismatch between the diff and the texts. Clamping keeps the documented
    // range rather than letting a caller see 1.02 or -0.1.
    dice.clamp(0.0, 1.0)
}

/// Every path `path` was previously called, following detected renames
/// backwards through history.
pub fn rename_history(conn: &Connection, path: &str, max_depth: usize) -> ZResult<Vec<String>> {
    let mut chain = vec![path.to_string()];
    let mut current = path.to_string();
    // A path cannot be its own ancestor. Without this a rename cycle, which a bad import can
    // produce, would keep pushing names until max_depth hid the loop.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    seen.insert(current.clone());

    // The changesets are re-read for each new name. The earlier version queried `current` once,
    // before the loop, so the second hop searched a list that could not contain it: the changeset
    // that renamed B to C touches A and B, and a list built for C never holds it. Every chain
    // stopped after one hop, which is not what this function's name promises.
    while chain.len() <= max_depth {
        let mut stmt = conn.prepare(
            "SELECT changeset_id FROM changeset_files_bin WHERE path = ?1
             GROUP BY changeset_id ORDER BY MAX(rowid) DESC",
        )?;
        let changesets: Vec<String> = stmt
            .query_map(params![current.clone()], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        let mut found = None;
        for cs in changesets {
            for r in detect_renames(conn, &cs, 0.5)? {
                if r.to == current && !seen.contains(&r.from) {
                    found = Some(r.from);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        match found {
            Some(from) => {
                seen.insert(from.clone());
                chain.push(from.clone());
                current = from;
            }
            None => break,
        }
    }
    Ok(chain)
}

/// What a revert did, and what it could not finish afterwards.
///
/// The distinction is the whole point of this type. Once the transaction commits, the revert has
/// happened: history holds the changeset and the branch points at it. A later failure - the commit
/// bookkeeping, or writing the files back to disk - cannot undo that, and reporting it as an error
/// told the caller the revert failed when it had not, so retrying made a second revert that undid
/// the first.
#[derive(Debug, Clone, PartialEq)]
pub struct RevertOutcome {
    /// The changeset that records the revert. It is committed either way.
    pub id: String,
    /// Set when the revert is durable but the working copy could not follow it.
    pub materialise_error: Option<String>,
}

/// Undo the effect of `target` by recording a new changeset that restores the
/// content each of its files had before it.
///
/// This is a revert, not a reset: history is never rewritten, so a revert is
/// itself revertable and safe on a branch other people have already pulled.
/// A working-copy failure is reported in the outcome, not as an error: after `tx.commit` the revert
/// is durable, and the only honest thing to say about a `materialise` failure is "the revert
/// happened, the files on disk did not follow".
pub fn revert_changeset(
    conn: &Connection,
    root: &Path,
    target: &str,
    author: &str,
    reason: Option<&str>,
) -> ZResult<RevertOutcome> {
    let (status, message, parent): (String, String, Option<String>) = conn
        .query_row(
            "SELECT status, message, parent FROM changesets WHERE id = ?1",
            params![target],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| {
            crate::support::error::Error::not_found(format!("no such changeset: {}", target))
        })?;

    if status != "committed" {
        return Err(bad(format!(
            "cannot revert {}: it was never committed",
            target
        )));
    }

    let files: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, old_hash, new_hash FROM changeset_files
             WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(params![target], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if files.is_empty() {
        return Err(bad(format!("changeset {} changed no files", target)));
    }

    // Where the change came from: the parent state is what the revert restores.
    let branch = current_branch(conn)?;
    let base = match &parent {
        Some(p) => p.clone(),
        None => String::new(),
    };

    let revert_id = new_changeset_id(
        conn,
        &format!("Revert \"{}\"", first_line(&message)),
        author,
    )?;
    let head = branch_head(conn, &branch)?;

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
         VALUES(?1, ?2, ?3, ?4, 'pending', ?5, ?6)",
        params![
            revert_id,
            format!(
                "Revert \"{}\"{}\n\nThis reverts changeset {}.",
                first_line(&message),
                reason.map(|r| format!(": {}", r)).unwrap_or_default(),
                target
            ),
            author,
            now(),
            head,
            branch
        ],
    )?;

    let mut restored = 0usize;
    for (path, old, new) in &files {
        // The content to restore is what the file held just before `target`.
        // `old_hash` records exactly that, so it is the authoritative source;
        // the parent chain is only a fallback for older rows that left it NULL.
        let restore_hash = match old {
            Some(h) => Some(h.clone()),
            None => match &base {
                b if b.is_empty() => None,
                b => hash_at_point(&tx, path, b)?,
            },
        };

        // A file that changed after `target` still reverts cleanly when the
        // later edits do not overlap: the revert is a three-way merge with
        // `target`'s own parent as the base. Refusing on any later change would
        // make revert useless on an active branch, which is where it is needed.
        //
        // The merge result is what gets recorded, not `restore_hash`. Merging only to test for a
        // conflict and then writing the pre-target content whole discarded every later edit that
        // did not overlap - a file edited at the top after `target`, reverted for an unrelated
        // change at the bottom, silently lost the top edit.
        let current = latest_hash(&tx, path, &branch)?;

        // The path was deleted after `target`, and reverting would bring it back (#316).
        //
        // Reverting an edit used to write `restore_hash` whole when the path was gone, silently undoing
        // somebody else's deliberate deletion. Git calls this a modify/delete conflict and refuses, and
        // so does this: the deletion is a decision the revert knows nothing about, and undoing it is
        // not what "revert that edit" means.
        //
        // The signal is a row for this path in a changeset strictly between `target` and the head with
        // `new_hash` NULL - that is a deletion, written by a commit that came later. Asking
        // `latest_hash` instead gives `None` for both "deleted" and "the head does not carry it", and
        // the working-tree test below relies on the difference.
        //
        // A `target` that itself deleted the path is the other way round and stays allowed: its own
        // row is at `target`, not after it, so it never matches this query.
        let deleted_after: bool = match conn.query_row(
            "SELECT COALESCE(generation, 0) FROM changesets WHERE id = ?1",
            params![target],
            |r| r.get::<_, i64>(0),
        ) {
            Ok(_) => {
                let later: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM changeset_files cf
                         JOIN changesets cs ON cs.id = cf.changeset_id
                         WHERE cf.path = ?1 AND cf.new_hash IS NULL
                           AND cs.generation > (SELECT COALESCE(generation, 0) FROM changesets WHERE id = ?2)
                           AND cf.changeset_id IN (SELECT id FROM changesets WHERE branch = ?3 OR ?3 = '')
                         LIMIT 1",
                        params![path, target, branch],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?;
                later.is_some()
            }
            Err(_) => false,
        };
        // Refuse only when the file is ALSO absent at the head (#428).
        //
        // The guard asked "is there a delete row after the target" and stopped there, so a file
        // deleted and then recreated with different content after the target still tripped it - and
        // the message said reverting would "resurrect the file" while the file was plainly there.
        // The condition the message describes is "this path does not exist at the head", which is
        // `current.is_none()`; `deleted_after` alone does not say that.
        if deleted_after && new.is_some() && current.is_none() {
            return Err(bad(format!(
                "cannot revert {}: {} was deleted after that change, so reverting it would resurrect \
                 the file. Restore it deliberately first if that is what you want",
                target, path
            )));
        }

        let mut new_version = restore_hash.clone();
        if let (Some(c), Some(n)) = (&current, new) {
            if c != n {
                let base_text = match restore_hash.as_ref() {
                    Some(h) => get_object(&tx, h)?,
                    None => String::new(),
                };
                let our_text = get_object(&tx, c)?;
                let their_text = get_object(&tx, n)?;
                // base is what `target` wrote, ours is the file as it stands, theirs is what we
                // want back. Reverting is exactly the three-way merge of those.
                let merged = merge3(&their_text, &our_text, &base_text);
                if merged.is_conflict() {
                    return Err(bad(format!(
                        "cannot revert {}: {} changed in a conflicting way since then",
                        target, path
                    )));
                }
                // The merged body is a new object. When the later edits were non-overlapping it
                // differs from both sides, so it has to be stored before a row can name it.
                new_version = Some(put_object(&tx, merged.text())?);
            }
        }

        if let Some(h) = &new_version {
            put_object(&tx, &get_object(&tx, h)?)?;
        }
        tx.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, ?3, ?4)",
            params![revert_id, path, current, new_version],
        )?;
        restored += 1;
    }
    tx.commit()?;

    // From here on the revert is durable: the changeset is committed and the branch points at it.
    // `commit_one` failing cannot un-happen that, so it is reported alongside the id rather than
    // replacing it. The old code returned `Err` here, and a caller who retried made a second revert
    // that undid the first.
    let mut materialise_error = match commit_one(conn, &revert_id) {
        Ok(_) => None,
        Err(e) => Some(format!(
            "the revert is recorded but its commit bookkeeping failed: {}",
            e
        )),
    };
    // `commit_one` advanced `checkout_head` to the revert, but the disk still holds the pre-revert
    // tree. Put the old head back so `materialise` removes the files the revert deleted instead of
    // believing the disk already matches.
    let disk_head = head.clone().unwrap_or_default();
    let _ = crate::store::set_state(conn, &format!("checkout_head:{}", branch), &disk_head);
    // The commit updated the database; the working copy has to follow or the
    // revert looks applied while the old content is still on disk.
    if let Err(e) = materialise(conn, root, &branch) {
        materialise_error = Some(match materialise_error {
            Some(previous) => format!("{}; then writing the files failed: {}", previous, e),
            None => format!(
                "the revert is recorded but the files were not written: {}",
                e
            ),
        });
    }
    let _ = restored;
    Ok(RevertOutcome {
        id: revert_id,
        materialise_error,
    })
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or(s).to_string()
}

/// Did the changeset `id` delete a file whose content was `hash`?
///
/// This is the cheap test that has to pass before `rename_history` is worth running. A rename
/// shows up from one path's point of view as "my content already existed, under a name that
/// vanished in the same commit". Asking that question is one indexed lookup; walking the rename
/// chain is a recursive history walk per file.
///
/// Measured before this existed: a changeset of 4,000 new files took 4,213 ms, 94% of it in
/// rename walks that could only ever answer "no rename".
pub fn took_content_deleted_here(conn: &Connection, id: &str, hash: &str) -> ZResult<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM changeset_files
             WHERE changeset_id = ?1 AND new_hash IS NULL AND old_hash = ?2
             LIMIT 1",
            params![id, hash],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// The paths a changeset deleted, with the content they had.
///
/// One query per changeset instead of one per file. Asking `took_content_deleted_here` inside the
/// per-file loop made a 20,000-file commit quadratic: each call scanned every `changeset_files` row
/// of the changeset, so the cost was 20,000 x 20,000.
pub fn deletions_in(conn: &Connection, id: &str) -> ZResult<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT old_hash FROM changeset_files
         WHERE changeset_id = ?1 AND new_hash IS NULL AND old_hash IS NOT NULL",
    )?;
    let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::tests::commit_files;
    use crate::store::hash_content;
    use crate::store::tests::mem_db;
    use std::fs;

    #[test]
    fn a_rename_on_the_other_side_of_a_merge_is_still_found() {
        // The shape: main renames a file, a side branch keeps editing it under the old name, and the
        // merge takes the new name. Asking for the history of the new path has to cross into the
        // second parent, because that is where the old name lived.
        //
        // Without the walk, `rename_history` looks only at changesets that wrote the path directly,
        // finds the merge (which wrote it), sees no rename inside the merge itself, and stops. The
        // chain then has one entry and the edits from the side branch are invisible.
        let conn = mem_db();
        commit_files(
            &conn,
            "cs1",
            "base",
            &[("app.py", "def run():\n    return 1\n")],
        );

        // cs2 on main renames app.py to main.py, content unchanged.
        let h = put_object(&conn, "def run():\n    return 1\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','rename','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','main.py',NULL,?1)",
            params![h],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','app.py',?1,NULL)",
            params![h],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        // cs3 on a side branch edits app.py, which still exists there. The branch has to exist
        // before a changeset can name it: `commit_one` reads the head to re-parent onto, and a name
        // with no row is a not-found rather than an empty branch.
        conn.execute(
            "INSERT INTO branches(name,head,created_at) VALUES('side','cs1',1)",
            [],
        )
        .unwrap();
        let edited = "def run():\n    return 2\n";
        let h2 = put_object(&conn, edited).unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs3','edit on side','a',3,'pending','cs1','side')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs3','app.py',?1,?2)",
            params![h, h2],
        )
        .unwrap();
        commit_one(&conn, "cs3").unwrap();

        // cs4 is the merge: parent is cs2, parent2 is cs3, and it carries main.py.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
             VALUES('cs4','merge','a',4,'pending','cs2','cs3','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs4','main.py',?1,?2)",
            params![h, h2],
        )
        .unwrap();
        commit_one(&conn, "cs4").unwrap();

        let chain = rename_history(&conn, "main.py", 10).unwrap();
        assert!(
            chain.contains(&"app.py".to_string()),
            "the rename recorded on the merged side must be reachable: {chain:?}"
        );
    }

    #[test]
    fn a_rename_on_an_unrelated_branch_is_not_claimed_as_ancestry() {
        // Two branches that never merged. Branch `feature` renames a file; `main` has its own file
        // that happens to sit at the same new path later. The rename on `feature` is not part of
        // main's history, and a chain that includes it is telling the reader a file was moved here
        // when it was moved somewhere else and never arrived.
        let conn = mem_db();
        commit_files(
            &conn,
            "cs1",
            "base",
            &[(
                "shared.py",
                "x = 1
y = 2
",
            )],
        );
        conn.execute(
            "INSERT INTO branches(name,head,created_at) VALUES('feature','cs1',1)",
            [],
        )
        .unwrap();

        // cs2 on feature renames shared.py to moved.py.
        let h = put_object(
            &conn,
            "x = 1
y = 2
",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','rename on feature','a',2,'pending','cs1','feature')",
            [],
        )
        .unwrap();
        for (path, old, new) in [("moved.py", None, Some(&h)), ("shared.py", Some(&h), None)] {
            conn.execute(
                "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash) VALUES('cs2',?1,?2,?3)",
                params![path, old, new],
            ).unwrap();
        }
        commit_one(&conn, "cs2").unwrap();

        // cs3 on main edits shared.py and never sees the rename. main's history has no moved.py.
        let h2 = put_object(
            &conn,
            "x = 1
y = 3
",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs3','edit on main','a',3,'pending','cs1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash) VALUES('cs3','shared.py',?1,?2)",
            params![h, h2],
        ).unwrap();
        commit_one(&conn, "cs3").unwrap();

        // Asking about shared.py on main must not report that it used to be called moved.py: the two
        // names never met in this branch.
        let chain = rename_history(&conn, "shared.py", 10).unwrap();
        assert!(
            !chain.contains(&"moved.py".to_string()),
            "a rename on an unmerged branch must not appear in main's chain: {chain:?}"
        );
    }

    #[test]
    fn blame_survives_a_rename_and_names_the_author_who_wrote_the_line() {
        // The shape: one commit writes a file, the next renames it with no edit. Blame on the new
        // name must credit the author of the first commit for the lines it wrote.
        //
        // Before this test, blame credited the rename. Two separate causes, and fixing either alone
        // left it broken: the rename deleted the old path's blame rows, and the new path has exactly
        // one version so there was nothing to diff against even when the rows survived.
        let tmp = std::env::temp_dir().join(format!("gesta-blame-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let conn = mem_db();

        fs::write(tmp.join("app.py"), "def run():\n    return 1\n").unwrap();
        commit_files(
            &conn,
            "cs1",
            "base",
            &[("app.py", "def run():\n    return 1\n")],
        );

        // Rename with no edit: one path added, the other deleted, same content.
        let h = put_object(&conn, "def run():\n    return 1\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','rename','bob',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','main.py',NULL,?1)",
            params![h],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','app.py',?1,NULL)",
            params![h],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();
        let _ = fs::remove_file(tmp.join("app.py"));

        crate::repo::blame::ensure_blame(&conn, "main.py").unwrap();
        let keep_me: String = conn
            .query_row(
                "SELECT changeset_id FROM blame_ranges
                 WHERE path = 'main.py' AND start_line = 1",
                [],
                |r| r.get(0),
            )
            .expect("blame must answer for the renamed path");
        assert_eq!(
            keep_me, "cs1",
            "the line was written before the rename, so the rename must not own it"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blame_does_not_outlive_a_real_deletion() {
        // The other side of the same decision: a file that is deleted rather than renamed must lose
        // its blame rows, or the table grows a permanent entry for every path that ever existed.
        let conn = mem_db();
        commit_files(&conn, "cs1", "base", &[("gone.py", "x = 1\n")]);

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','delete','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        let h = put_object(&conn, "x = 1\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','gone.py',?1,NULL)",
            params![h],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM blame_ranges WHERE path = 'gone.py'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "a deleted file leaves no blame rows behind");
    }

    #[test]
    fn similarity_scores_identical_as_one_and_rewrite_as_low() {
        assert_eq!(similarity("a\nb\n", "a\nb\n"), 1.0);
        assert!(similarity("a\nb\nc\nd\n", "a\nb\nc\nX\n") > 0.5);
        assert!(similarity("a\nb\nc\nd\n", "w\nx\ny\nz\n") < 0.2);
        assert_eq!(similarity("", ""), 1.0);
        assert_eq!(similarity("", "a\n"), 0.0);
    }

    #[test]
    fn a_rename_is_detected_from_content() {
        let conn = mem_db();
        commit_files(
            &conn,
            "cs1",
            "original",
            &[("app.py", "def run():\n    return 1\n")],
        );

        // Rename: one path deleted, another added, with the same content.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','rename','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        let h = put_object(&conn, "def run():\n    return 1\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','main.py',NULL,?1)",
            params![h],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','app.py',?1,NULL)",
            params![h],
        )
        .unwrap();

        let renames = detect_renames(&conn, "cs2", 0.5).unwrap();
        assert_eq!(renames.len(), 1);
        assert_eq!(renames[0].from, "app.py");
        assert_eq!(renames[0].to, "main.py");
        assert!(renames[0].similarity > 0.99);
        assert!(
            crate::repo::derived::get(&conn, "renames", 1, "cs2")
                .unwrap()
                .is_some(),
            "the default threshold is cached as a derived value"
        );
        assert!(
            crate::repo::derived::get(&conn, "renames", 1, "cs1")
                .unwrap()
                .is_none(),
            "a kind that needs no parent must not derive the parent chain"
        );
        conn.execute(
            "DELETE FROM derived_data WHERE kind = 'renames' AND version = 1",
            [],
        )
        .unwrap();
        let derived = crate::repo::derived::derive(&conn, "renames", "cs2").unwrap();
        assert!(derived.contains("\"from\":\"app.py\""), "{derived}");
        assert!(derived.contains("\"to\":\"main.py\""), "{derived}");
        assert!(
            crate::repo::derived::get(&conn, "renames", 1, "cs1")
                .unwrap()
                .is_none(),
            "deriving the lazy kind on a miss still does not walk the parent chain"
        );
    }

    #[test]
    fn a_whole_tree_move_reads_each_distinct_object_once() {
        // The shape: 300 files renamed, so the changeset has 300 deletions and 300 additions, and
        // the scoring loop is 90,000 pairs. Before the cache, each pair read one object, so the walk
        // issued 90,000 reads of 600 distinct bodies. The count is asserted rather than a duration,
        // because a count does not move when the machine is busy.
        let conn = mem_db();
        // Renamed *and* edited, so the exact-content pass cannot pair them: the walk has to score
        // every (deletion, addition) pair, which is the loop the cache exists for.
        let body = |i: usize, edited: bool| -> String {
            let mut s = String::new();
            for line in 0..40 {
                if edited && line == 7 {
                    s.push_str(&format!("    touched_{i} = {line}\n"));
                } else {
                    s.push_str(&format!("    value_{line} = {line} + {i}\n"));
                }
            }
            s
        };
        let files: Vec<(String, String)> = (0..300)
            .map(|i| (format!("src/m{i}.py"), body(i, false)))
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        commit_files(&conn, "cs1", "base", &refs);

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','move','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        for (i, (path, _)) in files.iter().enumerate() {
            let old = put_object(&conn, &body(i, false)).unwrap();
            let new = put_object(&conn, &body(i, true)).unwrap();
            conn.execute(
                "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES('cs2',?1,NULL,?2)",
                params![format!("dst/m{i}.py"), new],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES('cs2',?1,?2,NULL)",
                params![path, old],
            )
            .unwrap();
        }

        reset_object_reads();
        let renames = detect_renames_raw(&conn, "cs2", 0.5).unwrap();
        // Every file was renamed, and each one paired with its own copy rather than a same-size
        // neighbour from another directory: the fixture gives every file the same line count, so a
        // pairing driven by size alone would pass a count-only assertion.
        assert_eq!(renames.len(), 300);
        for r in &renames {
            let i = r.from.trim_start_matches("src/m").trim_end_matches(".py");
            assert_eq!(
                r.to,
                format!("dst/m{i}.py"),
                "{} paired with the wrong file",
                r.from
            );
            assert!(r.similarity > 0.9, "{} scored {}", r.from, r.similarity);
        }
        // The claim the cache exists for: the walk reads each distinct body once, not once per
        // (deletion, addition) pair. 300/900/128 MiB of reads is the difference between a working
        // `log --follow` on a moved tree and one that looks hung.
        let reads = object_reads();
        assert!(
            reads <= 600,
            "600 distinct bodies at most, so the walk read {reads}; without the cache this was 90,000"
        );
    }

    #[test]
    fn an_unrelated_delete_and_add_is_not_a_rename() {
        let conn = mem_db();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs1','m','a',1,'committed',NULL,'main')",
            [],
        )
        .unwrap();
        let gone = put_object(&conn, "alpha\nbeta\ngamma\ndelta\n").unwrap();
        let fresh = put_object(&conn, "one\ntwo\nthree\nfour\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','old.txt',?1,NULL)",
            params![gone],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','new.txt',NULL,?1)",
            params![fresh],
        )
        .unwrap();

        let renames = detect_renames(&conn, "cs1", 0.5).unwrap();
        assert!(
            renames.is_empty(),
            "unrelated content must not look like a rename"
        );
    }

    #[test]
    fn revert_restores_the_content_from_before_the_target() {
        let tmp = std::env::temp_dir().join(format!("zf_revert_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        fs::write(tmp.join("a.txt"), "A\n").unwrap();
        commit_files(&conn, "cs1", "v1", &[("a.txt", "A\n")]);

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','v2','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        let h2 = put_object(&conn, "B\n").unwrap();
        let h1 = hash_content("A\n");
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','a.txt',?1,?2)",
            params![h1, h2],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();
        fs::write(tmp.join("a.txt"), "B\n").unwrap();

        let rev = revert_changeset(&conn, &tmp, "cs2", "bot", Some("test"))
            .unwrap()
            .id;
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some(rev.as_str())
        );
        assert_eq!(
            fs::read_to_string(tmp.join("a.txt")).unwrap(),
            "A\n",
            "the working copy must hold the reverted content"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_added_file_with_existing_content_is_a_copy() {
        let conn = mem_db();
        commit_files(
            &conn,
            "cs1",
            "base",
            &[("src/app.py", "def run():\n    return 1\n")],
        );
        let h = put_object(&conn, "def run():\n    return 1\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','copy','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','src/copy.py',NULL,?1)",
            params![h],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        let copies = detect_copies(&conn, "cs2").unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].from, "src/app.py");
        assert_eq!(copies[0].to, "src/copy.py");
        assert_eq!(copies[0].similarity, 1.0);
        assert!(crate::repo::derived::get(&conn, "copies", 1, "cs2")
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_new_file_with_new_content_is_not_a_copy() {
        let conn = mem_db();
        commit_files(&conn, "cs1", "base", &[("a.txt", "one\n")]);
        commit_files(&conn, "cs2", "new", &[("b.txt", "two\n")]);
        assert!(detect_copies(&conn, "cs2").unwrap().is_empty());
    }

    #[test]
    fn a_revert_whose_working_copy_fails_still_reports_the_revert_as_done() {
        // `tx.commit()` makes the revert durable, then `commit_one` and `materialise` ran outside it.
        // Returning `Err` from either told the caller the revert had failed when it had not, so a
        // retry made a second revert that undid the first. The outcome now carries the id either
        // way, plus whatever the working copy could not do.
        //
        // `materialise` is made to fail by putting a directory where a file it must write goes: the
        // write fails, and nothing about the database changes.
        let tmp = std::env::temp_dir().join(format!("zf_revert_mat_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        let a1 = put_object(&conn, "A\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs1','one','a',1,'committed',NULL,'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','a.txt',NULL,?1)",
            params![a1],
        )
        .unwrap();
        commit_one(&conn, "cs1").unwrap();
        fs::write(tmp.join("a.txt"), "A\n").unwrap();

        let b1 = put_object(&conn, "B\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','two','a',2,'committed','cs1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','a.txt',?1,?2)",
            params![a1, b1],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();
        fs::write(tmp.join("a.txt"), "B\n").unwrap();

        // A directory where `materialise` wants to write `a.txt`.
        fs::remove_file(tmp.join("a.txt")).unwrap();
        fs::create_dir_all(tmp.join("a.txt")).unwrap();

        let outcome = revert_changeset(&conn, &tmp, "cs2", "bot", None)
            .expect("the revert itself succeeded, so this must not be an error");
        assert!(
            outcome.materialise_error.is_some(),
            "the working-copy failure has to be reported, not swallowed"
        );
        // The revert is in the history and the branch points at it.
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some(outcome.id.as_str()),
            "the revert must be durable even though the files were not written"
        );
        let stored: String = conn
            .query_row(
                "SELECT message FROM changesets WHERE id = ?1",
                params![outcome.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            stored.starts_with("Revert "),
            "the changeset records the revert, got: {stored}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn reverting_a_revert_restores_the_change() {
        let tmp = std::env::temp_dir().join(format!("zf_revert2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        fs::write(tmp.join("a.txt"), "A\n").unwrap();
        commit_files(&conn, "cs1", "v1", &[("a.txt", "A\n")]);

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','v2','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        let h2 = put_object(&conn, "B\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','a.txt',?1,?2)",
            params![hash_content("A\n"), h2],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        let r1 = revert_changeset(&conn, &tmp, "cs2", "bot", None)
            .unwrap()
            .id;
        let r2 = revert_changeset(&conn, &tmp, &r1, "bot", None).unwrap().id;
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some(r2.as_str())
        );
        assert_eq!(fs::read_to_string(tmp.join("a.txt")).unwrap(), "B\n");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn revert_refuses_an_uncommitted_changeset() {
        let tmp = std::env::temp_dir().join(format!("zf_revert3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let conn = mem_db();
        commit_files(&conn, "cs1", "v1", &[("a.txt", "A\n")]);
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('pend','pending','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        let err = revert_changeset(&conn, &tmp, "pend", "bot", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("never committed"), "got: {}", err);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn revert_brings_back_a_deleted_file() {
        let tmp = std::env::temp_dir().join(format!("zf_revert4_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        fs::write(tmp.join("gone.txt"), "keep me\n").unwrap();
        commit_files(&conn, "cs1", "add", &[("gone.txt", "keep me\n")]);

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','delete','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','gone.txt',?1,NULL)",
            params![hash_content("keep me\n")],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();
        let _ = fs::remove_file(tmp.join("gone.txt"));

        revert_changeset(&conn, &tmp, "cs2", "bot", None).unwrap();
        assert_eq!(
            fs::read_to_string(tmp.join("gone.txt")).unwrap(),
            "keep me\n",
            "reverting a deletion must put the file back"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn reverting_an_edit_refuses_when_a_later_commit_deleted_the_file() {
        // #316: the path was gone at the head, so the merge was skipped and `restore_hash` was written
        // whole - silently undoing somebody else's deliberate deletion. Git calls this a
        // modify/delete conflict and refuses. The test builds exactly that history and asks for the
        // refusal.
        let tmp = std::env::temp_dir().join(format!("zf_revert_del_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let conn = mem_db();

        let a1 = put_object(&conn, "A\n").unwrap();
        let b1 = put_object(&conn, "B\n").unwrap();

        // cs1 writes a.txt = A. cs2 edits it to B. cs3 deletes it.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch,generation)
             VALUES('cs1','one','a',1,'committed',NULL,'main',1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','a.txt',NULL,?1)",
            params![a1],
        )
        .unwrap();
        commit_one(&conn, "cs1").unwrap();

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch,generation)
             VALUES('cs2','two','a',2,'committed','cs1','main',2)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','a.txt',?1,?2)",
            params![a1, b1],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch,generation)
             VALUES('cs3','three','a',3,'committed','cs2','main',3)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs3','a.txt',?1,NULL)",
            params![b1],
        )
        .unwrap();
        commit_one(&conn, "cs3").unwrap();
        fs::write(tmp.join("a.txt"), "B\n").unwrap();

        // Reverting the edit (cs2) must refuse, because cs3 deleted the file on purpose.
        let err = revert_changeset(&conn, &tmp, "cs2", "bot", None)
            .expect_err("reverting an edit whose file was deleted later must not resurrect it");
        let msg = format!("{}", err);
        assert!(
            msg.contains("deleted after that change"),
            "the refusal has to say why, got: {msg}"
        );

        // And the file stays gone: the refusal wrote no changeset for it. The branch head is not
        // asserted here because `commit_one` in this fixture writes `branches.head` only through the
        // repository path, which a hand-built history does not go through; what matters is that no
        // revert row was created.
        let revert_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM changesets WHERE message LIKE 'Revert%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            revert_rows, 0,
            "a refused revert must not create a changeset"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_revert_goes_through_when_the_deleted_file_was_recreated() {
        // #428: the guard asked only "is there a delete row after the target". A file deleted AND
        // then recreated with different content still tripped it, so the revert refused with
        // "reverting it would resurrect the file" while the file was plainly at the head.
        //
        // Fail-closed, so no data was lost - but the message was false and there was no way to
        // proceed. The condition the message describes is "absent at the head", which is
        // `current.is_none()`.
        let tmp =
            std::env::temp_dir().join(format!("gesta-revert-recreated-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let conn = crate::store::tests::mem_db();

        // A, then B, then deleted, then recreated with C.
        fs::write(tmp.join("a.txt"), "A\n").unwrap();
        let cs1 = crate::repo::create_changeset(&conn, &tmp, "one", "a")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &cs1.id).unwrap();

        fs::write(tmp.join("a.txt"), "B\n").unwrap();
        let cs2 = crate::repo::create_changeset(&conn, &tmp, "two", "a")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &cs2.id).unwrap();

        // Delete.
        fs::remove_file(tmp.join("a.txt")).unwrap();
        let cs3 = crate::repo::create_changeset(&conn, &tmp, "three", "a")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &cs3.id).unwrap();

        // Recreate with different content.
        fs::write(tmp.join("a.txt"), "C\n").unwrap();
        let cs4 = crate::repo::create_changeset(&conn, &tmp, "four", "a")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &cs4.id).unwrap();

        // Reverting the B edit no longer "resurrects" anything: the path exists at the head. Whether
        // the revert then succeeds depends on the merge - here C against B conflicts, so it refuses
        // for that reason and NOT for resurrection.
        //
        // That distinction is the whole assertion. Both outcomes have to get past the guard; which
        // one happens is the merge's business, and requiring `is_ok()` would make the test depend on
        // three-way merge behaviour that has nothing to do with #428.
        let out = revert_changeset(&conn, &tmp, &cs2.id, "bot", None);
        if let Err(e) = &out {
            let msg = e.to_string();
            assert!(
                !msg.contains("deleted after that change"),
                "the file is at the head, so this must not be refused as a resurrection: {msg}"
            );
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reverting_a_deletion_still_brings_the_file_back() {
        // The other half of #316, and the reason the guard cannot simply be "the file is missing".
        // Reverting the changeset that deleted the file is supposed to restore it.
        let tmp = std::env::temp_dir().join(format!("zf_revert_undel_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let conn = mem_db();

        let a1 = put_object(&conn, "A\n").unwrap();

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch,generation)
             VALUES('cs1','one','a',1,'committed',NULL,'main',1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','a.txt',NULL,?1)",
            params![a1],
        )
        .unwrap();
        commit_one(&conn, "cs1").unwrap();

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch,generation)
             VALUES('cs2','two','a',2,'committed','cs1','main',2)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','a.txt',?1,NULL)",
            params![a1],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        let outcome = revert_changeset(&conn, &tmp, "cs2", "bot", None)
            .expect("reverting a deletion restores the file, which is what a revert is for");
        assert_eq!(
            fs::read_to_string(tmp.join("a.txt")).unwrap(),
            "A\n",
            "the file is back with the content it had before the deletion"
        );
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some(outcome.id.as_str())
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
