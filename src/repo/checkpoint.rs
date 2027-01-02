//! Checkpoints: a snapshot taken before an edit, so a session that dies can still be resumed.
//!
//! An agent that edits files through MCP has a failure mode no human has: the process is killed
//! between two edits, and whatever it had not committed exists only on disk. `git` answers that with
//! dirty state; a stash answers it by moving the work aside, which is the wrong move in the middle of
//! a run. A checkpoint answers it by recording the tree where it stands and leaving the working tree
//! alone, so the next process reads the same files and can also ask what the tree looked like before
//! the write that killed it.
//!
//! A checkpoint is a manifest of the whole working tree - every path, its mode, and the hash of its
//! content - kept beside the objects that content is already stored in. It is deliberately not a
//! changeset. The first version wrote one through `create_changeset_scoped` and restored it through
//! `repo::restore_at_changeset`, which was the shortest path, and it made every checkpoint a row that
//! `gesta_fix` and `gesta_changeset list` then had to reason about: an agent that took a checkpoint
//! before each write saw pending work it never wrote, and `gesta_fix` committed the checkpoint itself.
//! A snapshot of state must not be a change to it. The manifest keeps the two apart - nothing appears
//! in the history, and no command that counts uncommitted work counts a checkpoint.

use crate::repo;
use crate::repo::diff::target_inside;
use crate::repo::{make_symlink, strip_control};
use crate::support::paths::is_removable_entry;
use crate::{bad, ZResult};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeMap;
use std::path::Path;

/// One checkpoint: which tree, on which branch, for which session, and why it was taken.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub id: i64,
    pub session: Option<String>,
    pub branch: String,
    /// The branch head when the checkpoint was taken, so a restore can say what moved since.
    pub head: Option<String>,
    /// One line per path in the tree: kind, hash, path, separated by tabs. Private to this module;
    /// `mcp_json` and the CLI show the file count, not the manifest.
    manifest: String,
    pub note: String,
    /// How many paths this checkpoint changed against the branch head, which is what the caller
    /// reads to know whether the snapshot holds its work. The manifest covers the whole tree.
    pub files: usize,
    pub created_at: i64,
}

/// Take a checkpoint of the working tree of `root`.
///
/// Returns `None` when there is nothing to record: the tree is empty, or it matches the last
/// checkpoint of this session exactly. The second case matters more than it looks. A write tool
/// checkpointing before every call would otherwise add a row per call even when the agent has not
/// written since the last one, and a list of forty identical checkpoints is a list nobody reads.
/// The comparison is over hashes, not paths: a session that appended to a file the previous
/// checkpoint already listed is exactly the state a checkpoint exists to keep.
pub fn save(
    conn: &Connection,
    root: &Path,
    session: Option<&str>,
    note: &str,
) -> ZResult<Option<Checkpoint>> {
    let branch = crate::store::current_branch(conn)?;
    let head = crate::store::branch_head(conn, &branch)?;
    let (manifest, files) = snapshot(conn, root, &branch)?;
    if manifest.is_empty() {
        return Ok(None);
    }
    if let Some(last) = latest(conn, session)? {
        if last.head == head && last.manifest == manifest {
            return Ok(None);
        }
    }
    conn.execute(
        "INSERT INTO checkpoints(session, branch, head, note, manifest, files, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![session, branch, head, note, manifest, files as i64, now()],
    )?;
    let id = conn.last_insert_rowid();
    Ok(Some(Checkpoint {
        id,
        session: session.map(|s| s.to_string()),
        branch,
        head,
        files,
        note: note.to_string(),
        manifest,
        created_at: now(),
    }))
}

/// The checkpoints of a session, newest first, or every checkpoint when no session is named.
pub fn list(conn: &Connection, session: Option<&str>) -> ZResult<Vec<Checkpoint>> {
    let sql = "SELECT id, session, branch, head, manifest, note, files, created_at
                 FROM checkpoints
                WHERE (?1 IS NULL OR session = ?1)
             ORDER BY id DESC";
    let mut st = conn.prepare(sql)?;
    let rows = st.query_map(rusqlite::params![session], read_row)?;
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
            "SELECT id, session, branch, head, manifest, note, files, created_at
               FROM checkpoints WHERE id = ?1",
            rusqlite::params![id],
            read_row,
        )
        .optional()?;
    found.ok_or_else(|| {
        bad(format!(
            "no checkpoint {id}; `gesta checkpoint list` names the ones there are"
        ))
    })
}

fn read_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Checkpoint> {
    Ok(Checkpoint {
        id: r.get(0)?,
        session: r.get(1)?,
        branch: r.get(2)?,
        head: r.get(3)?,
        manifest: r.get(4)?,
        note: r.get(5)?,
        files: r.get::<_, i64>(6)? as usize,
        created_at: r.get(7)?,
    })
}

/// Write a checkpoint's tree back to disk, returning how many files were written.
///
/// The branch is not moved. An agent resuming after a crash wants the files it had, not a rewritten
/// history: the checkpoint was never on the branch, so restoring it is a file operation and stays
/// reversible.
pub fn restore(conn: &Connection, root: &Path, id: i64) -> ZResult<(Checkpoint, usize)> {
    let mark = get(conn, id)?;
    let written = apply(conn, root, &mark.manifest)?;
    Ok((mark, written))
}

/// The whole tree under `root`, as manifest lines, and how many paths differ from the branch head.
///
/// The tree is the branch head's tracked paths with this session's changes laid over them, which is
/// what a full restore needs: a path deleted after the checkpoint has to be recreated, and a path
/// created after it has to be removed, so the snapshot cannot be a diff of the moment it was taken.
fn snapshot(conn: &Connection, root: &Path, branch: &str) -> ZResult<(String, usize)> {
    let committed = repo::committed_tree(conn, branch)?;
    let modes = crate::store::branch_modes(conn, branch)?;
    let delta = repo::diff_worktree(conn, root, branch)?;
    let attrs = crate::support::attributes::Rules::load(root);

    let mut tree: BTreeMap<String, (char, String)> = BTreeMap::new();
    for (path, hash) in &committed {
        let kind = match modes.get(path).map(String::as_str) {
            Some("120000") => 'l',
            Some("100755") => 'x',
            _ => 'f',
        };
        tree.insert(path.clone(), (kind, hash.clone()));
    }
    for path in delta.added.iter().chain(delta.modified.iter()) {
        let abs = root.join(path);
        let bytes = crate::store::walk::read_bytes(&abs)?;
        let base = committed.get(path).map(|hash| hash.as_str());
        let hash = crate::store::put_object_bytes_for_against(
            conn,
            &bytes,
            Some(path.as_str()),
            Some(&attrs),
            base,
        )?;
        let kind = match std::fs::symlink_metadata(&abs) {
            Ok(md) if md.file_type().is_symlink() => 'l',
            Ok(md) if has_execute_bit(&md) => 'x',
            _ => 'f',
        };
        tree.insert(path.clone(), (kind, hash));
    }
    for path in &delta.deleted {
        tree.remove(path);
    }
    let changed = delta.added.len() + delta.modified.len() + delta.deleted.len();

    let mut out = String::new();
    for (path, (kind, hash)) in &tree {
        out.push(*kind);
        out.push('\t');
        out.push_str(hash);
        out.push('\t');
        escape_into(&mut out, path);
        out.push('\n');
    }
    Ok((out, changed))
}

/// Whether the file carried an execute bit when the snapshot was taken. Windows has none: a file
/// runs by its extension, so every regular file is `f` there and a restore writes no mode.
#[cfg(unix)]
fn has_execute_bit(md: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn has_execute_bit(_: &std::fs::Metadata) -> bool {
    false
}

/// Give a restored file back its execute bit. A no-op on Windows, where the manifest never carries
/// `x`, so this half is never reached there; it exists so the crate compiles for that target.
#[cfg(unix)]
fn set_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn set_executable(_: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Put a manifest's tree on disk. Mirrors `repo::restore_at_changeset`, which this used to call:
/// symlinks as symlinks, never written through; paths removed rather than left behind.
fn apply(conn: &Connection, root: &Path, manifest: &str) -> ZResult<usize> {
    let attrs = crate::support::attributes::Rules::load(root);
    let mut written = 0usize;
    let mut present: Vec<String> = Vec::new();
    for line in manifest.lines() {
        let mut parts = line.splitn(3, '\t');
        let kind = parts.next().unwrap_or("f");
        let hash = parts.next().unwrap_or_default();
        let path = unescape(parts.next().unwrap_or_default());
        present.push(path.clone());
        let target = target_inside(root, &path)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = crate::store::get_object_bytes(conn, hash)?;
        if kind == "l" {
            let link_text = String::from_utf8_lossy(&content).to_string();
            if let Some(bad_char) = strip_control(&link_text) {
                return Err(bad(format!(
                    "refusing to create symlink {:?}: its target {:?} holds a control character, \
                     which no restore writes",
                    path, bad_char
                )));
            }
            match std::fs::symlink_metadata(&target) {
                Ok(_) => std::fs::remove_file(&target)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            make_symlink(&link_text, &target)?;
            written += 1;
            continue;
        }
        if let Ok(md) = std::fs::symlink_metadata(&target) {
            if md.file_type().is_symlink() {
                std::fs::remove_file(&target)?;
            } else if repo::diff::already_holds(&target, &content) {
                continue;
            }
        }
        let plan = crate::support::attributes::plan_for(&attrs, &path);
        let content = plan.checked_out(&content);
        crate::support::safe_write::write_safe(root, &path, &content)?;
        if kind == "x" {
            set_executable(&target)?;
        }
        written += 1;
    }
    // A path tracked at some point but absent from this snapshot has to go, or the checkout is a
    // union of two versions rather than the one asked for. Paths the snapshot never mentioned and
    // that were never tracked are the user's own files and are left alone, which is what
    // `restore_at_changeset` did with the same list.
    let mut all_stmt = conn.prepare("SELECT DISTINCT path FROM file_versions")?;
    let all: Vec<String> = all_stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for path in all {
        if present.iter().any(|p| p == &path) {
            continue;
        }
        let Ok(target) = target_inside(root, &path) else {
            continue;
        };
        if is_removable_entry(&target) {
            std::fs::remove_file(&target)?;
        }
    }
    // The disk now describes a snapshot, not a branch head, so no branch's tree describes it.
    if let Ok(branch) = crate::store::current_branch(conn) {
        crate::store::set_state(conn, &format!("checkout_head:{branch}"), "")?;
    }
    Ok(written)
}

fn latest(conn: &Connection, session: Option<&str>) -> ZResult<Option<Checkpoint>> {
    Ok(list(conn, session)?.into_iter().next())
}

/// Percent-escape the characters that would break a tab-separated line. A path may legally hold
/// either separator, and a manifest that reads back as a different tree is worse than one with a
/// readable path in it.
fn escape_into(out: &mut String, path: &str) {
    for ch in path.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            c => out.push(c),
        }
    }
}

fn unescape(path: &str) -> String {
    if !path.contains('%') {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len());
    let bytes = path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &path[i + 1..i + 3];
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v as char);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
