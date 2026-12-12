//! Checkpoints: a snapshot taken before an edit, so a session that dies can still be resumed.
//!
//! An agent that edits files through MCP has a failure mode no human has: the process is killed
//! between two edits, and whatever it had not committed exists only on disk. `git` answers that with
//! dirty state; a stash answers it by moving the work aside, which is the wrong move in the middle of
//! a run. A checkpoint answers it by recording the tree where it stands and leaving the working tree
//! alone, so the next process reads the same files and can also ask what the tree looked like before
//! the write that killed it.
//!
//! The snapshot is a pending changeset, the same machinery `changeset create` uses. Nothing here
//! writes files: a checkpoint adds a row and an object, and restoring it goes through
//! `repo::restore_at_changeset`, which is the path a person's `checkout --changeset` already takes.

use rusqlite::{Connection, OptionalExtension};
use std::path::Path;

use crate::{bad, ZResult};
use crate::repo;

/// One checkpoint: which tree, on which branch, for which session, and why it was taken.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub id: i64,
    pub session: Option<String>,
    pub branch: String,
    /// The branch head when the checkpoint was taken, so a restore can say what moved since.
    pub head: Option<String>,
    pub changeset: String,
    pub note: String,
    pub files: usize,
    pub created_at: i64,
}

/// Take a checkpoint of the working tree of `root`.
///
/// Returns `None` when there is nothing to record: the tree matches the branch head, or the last
/// checkpoint of this session was taken against exactly the same paths. The second case matters more
/// than it looks. A write tool checkpointing before every call would otherwise add a row and an
/// object per call even when the agent has not written since the last one, and a list of forty
/// identical checkpoints is a list nobody reads.
pub fn save(
    conn: &Connection,
    root: &Path,
    session: Option<&str>,
    note: &str,
    author: &str,
) -> ZResult<Option<Checkpoint>> {
    let branch = crate::store::current_branch(conn)?;
    let head = crate::store::branch_head(conn, &branch)?;
    let mut paths = fingerprint(conn, root, &branch)?;

    // Sorted and joined rather than hashed by a dependency: this string is compared with the row on
    // disk and never shown, so a readable value is easier to debug than a 64 character hex.
    paths.sort();
    paths.dedup();
    let digest = paths.join("\n");
    if paths.is_empty() {
        return Ok(None);
    }
    if let Some(last) = latest(conn, session)? {
        if last.head == head && last_digest(conn, last.id)? == digest {
            return Ok(None);
        }
    }

    let message = if note.is_empty() {
        "checkpoint".to_string()
    } else {
        format!("checkpoint: {note}")
    };
    let Some(cs) = repo::create_changeset_scoped(conn, root, &message, author, &[])? else {
        return Ok(None);
    };
    let files = cs.files.len() + cs.deleted.len();
    conn.execute(
        "INSERT INTO checkpoints(session, branch, head, changeset, note, digest, files, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![session, branch, head, cs.id, note, digest, files as i64, now()],
    )?;
    let id = conn.last_insert_rowid();
    Ok(Some(Checkpoint {
        id,
        session: session.map(|s| s.to_string()),
        branch,
        head,
        changeset: cs.id,
        note: note.to_string(),
        files,
        created_at: now(),
    }))
}

/// The checkpoints of a session, newest first, or every checkpoint when no session is named.
pub fn list(conn: &Connection, session: Option<&str>) -> ZResult<Vec<Checkpoint>> {
    let sql = "SELECT id, session, branch, head, changeset, note, files, created_at
                 FROM checkpoints
                WHERE (?1 IS NULL OR session = ?1)
             ORDER BY id DESC";
    let mut st = conn.prepare(sql)?;
    let rows = st.query_map(rusqlite::params![session], |r| {
        Ok(Checkpoint {
            id: r.get(0)?,
            session: r.get(1)?,
            branch: r.get(2)?,
            head: r.get(3)?,
            changeset: r.get(4)?,
            note: r.get(5)?,
            files: r.get::<_, i64>(6)? as usize,
            created_at: r.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// One checkpoint by id.
pub fn get(conn: &Connection, id: i64) -> ZResult<Checkpoint> {
    let found: Option<Checkpoint> = conn
        .query_row(
            "SELECT id, session, branch, head, changeset, note, files, created_at
               FROM checkpoints WHERE id = ?1",
            rusqlite::params![id],
            |r| {
                Ok(Checkpoint {
                    id: r.get(0)?,
                    session: r.get(1)?,
                    branch: r.get(2)?,
                    head: r.get(3)?,
                    changeset: r.get(4)?,
                    note: r.get(5)?,
                    files: r.get::<_, i64>(6)? as usize,
                    created_at: r.get(7)?,
                })
            },
        )
        .optional()?;
    found.ok_or_else(|| bad(format!("no checkpoint {id}; `gesta checkpoint list` names the ones there are")))
}

/// Write a checkpoint's tree back to disk, returning how many files were written.
///
/// The branch is not moved. An agent resuming after a crash wants the files it had, not a rewritten
/// history: the checkpoint was never on the branch, so restoring it is a file operation and stays
/// reversible.
pub fn restore(conn: &Connection, root: &Path, id: i64) -> ZResult<(Checkpoint, usize)> {
    let mark = get(conn, id)?;
    let written = repo::restore_at_changeset(conn, root, &mark.changeset)?;
    Ok((mark, written))
}

fn latest(conn: &Connection, session: Option<&str>) -> ZResult<Option<Checkpoint>> {
    Ok(list(conn, session)?.into_iter().next())
}

fn last_digest(conn: &Connection, id: i64) -> ZResult<String> {
    Ok(conn
        .query_row(
            "SELECT digest FROM checkpoints WHERE id = ?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

/// Every path this tree differs from the branch head in, with what is there now.
///
/// The digest has to name the content, not just the paths. It was the path list at first, and a
/// session that appended to a file the previous checkpoint already listed was told "nothing to
/// checkpoint" - the one state a checkpoint exists to keep was the one it dropped. Only the changed
/// files are hashed, which is the work `create_changeset_scoped` does next anyway.
fn fingerprint(conn: &Connection, root: &Path, branch: &str) -> ZResult<Vec<String>> {
    let d = repo::diff_worktree(conn, root, branch)?;
    let mut out = Vec::with_capacity(d.added.len() + d.modified.len() + d.deleted.len());
    for path in d.added.iter().chain(d.modified.iter()) {
        let hash = crate::store::hash_file(&root.join(path)).unwrap_or_default();
        out.push(format!("{path}\t{hash}"));
    }
    for path in &d.deleted {
        out.push(format!("{path}\tdeleted"));
    }
    Ok(out)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
