//! A queue of branches waiting to land, in the order they were queued.
//!
//! `land` already refuses to overwrite a target that moved, which is the guard a merge queue exists
//! for. What was missing is the queue itself: nothing recorded that branch B was meant to land after
//! branch A, so two writers landing by hand raced, and a series of reviewed changes landed in whatever
//! order someone typed them.
//!
//! The queue is a file in the store rather than a table, on purpose. It is short, it is read by
//! humans as often as by the tool, it has to survive a crash mid-land, and rewriting one small file
//! atomically gives that for fewer states than a table with a `status` column.
//!
//! Each entry records the head the branch had **when it was queued**. That is the review guarantee:
//! a branch that gained a commit after review is refused rather than landed, because what lands must
//! be what was read.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::support::error::{Code, Error};
use crate::ZResult;

/// One branch waiting to land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub branch: String,
    pub target: String,
    /// The branch head at the moment it was queued.
    pub head: String,
    /// Unix seconds, so a queue that sat for a week is visible as one.
    pub queued_at: i64,
}

fn io_err(path: &Path, e: &std::io::Error) -> Box<dyn std::error::Error> {
    Box::new(Error::new(
        Code::Other,
        format!("{}: {}", path.display(), e),
    ))
}

/// Where the queue lives: one file per repository, beside the database.
pub fn path(root: &Path) -> PathBuf {
    crate::repo_dir(root).join("queue")
}

fn parse(line: &str) -> Option<Entry> {
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() != 4 {
        return None;
    }
    Some(Entry {
        branch: f[0].trim().to_string(),
        target: f[1].trim().to_string(),
        head: f[2].trim().to_string(),
        queued_at: f[3].trim().parse().ok()?,
    })
}

/// Read the queue. A missing file is an empty queue, not an error: every repository starts with one.
pub fn read(root: &Path) -> ZResult<Vec<Entry>> {
    let p = path(root);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_err(&p, &e)),
    };
    Ok(text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .filter_map(parse)
        .collect())
}

/// Replace the queue in one step: write a temporary file, then rename it over the real one.
///
/// A queue half-written by a crash would either lose entries or land one twice, and both are worse
/// than the file being one version behind.
pub fn write(root: &Path, entries: &[Entry]) -> ZResult<()> {
    let p = path(root);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err(parent, &e))?;
    }
    let tmp = p.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp).map_err(|e| io_err(&tmp, &e))?;
        for e in entries {
            writeln!(f, "{}\t{}\t{}\t{}", e.branch, e.target, e.head, e.queued_at)
                .map_err(|e| io_err(&tmp, &e))?;
        }
        f.flush().map_err(|e| io_err(&tmp, &e))?;
    }
    std::fs::rename(&tmp, &p).map_err(|e| io_err(&p, &e))
}

/// Append one entry. Queuing the same branch twice on the same target is not an error: it is the
/// same request, and the position is what the caller wants to know.
pub fn enqueue(root: &Path, entry: Entry) -> ZResult<usize> {
    let mut entries = read(root)?;
    if let Some(pos) = entries
        .iter()
        .position(|e| e.branch == entry.branch && e.target == entry.target)
    {
        return Ok(pos + 1);
    }
    entries.push(entry);
    let pos = entries.len();
    write(root, &entries)?;
    Ok(pos)
}

/// Remove the first entry, and return it.
pub fn pop_front(root: &Path) -> ZResult<Option<Entry>> {
    let mut entries = read(root)?;
    if entries.is_empty() {
        return Ok(None);
    }
    let first = entries.remove(0);
    write(root, &entries)?;
    Ok(Some(first))
}

/// Empty the queue, and say how many entries that removed.
pub fn clear(root: &Path) -> ZResult<usize> {
    let n = read(root)?.len();
    write(root, &[])?;
    Ok(n)
}
