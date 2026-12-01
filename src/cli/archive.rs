//! `gesta archive`: a revision as a tar stream, the way `git archive` writes one.
//!
//! Written by hand rather than through a crate. The dependency list is chosen on purpose (see
//! `Cargo.toml`: every entry carries a reason), and ustar is a few 512-byte headers this file can
//! write correctly in a page. A crate would be one more thing to audit for a format whose newest
//! wrinkle here is 1988.
//!
//! Only what a `git archive` consumer needs is produced: regular files, mode 644, the commit time as
//! the mtime, and the paths as they appear in the tree. No directories, no symlinks, no pax extension
//! records: a tree of regular files is what `gesta` stores, and inventing the others here would be
//! writing a format this repository does not have.

use std::io::Write;

use crate::support::error::Error;
use crate::{bad, open_repo, ZResult};

const BLOCK: usize = 512;

/// One entry of a tar stream: everything a 512-byte header needs and the bytes that follow it.
struct Entry<'a> {
    path: &'a str,
    data: &'a [u8],
    mtime: i64,
}

/// Write a revision as a tar stream.
///
/// `-o` is optional and the default is stdout, because a pipe into `tar xf -` is the common use and
/// writing a temporary file to enable it would be the caller's job, not this command's.
pub fn cmd_archive(rev: Option<&str>, output: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let head = match rev {
        Some(r) => crate::store::resolve_rev(&conn, r)?.ok_or_else(|| {
            Error::not_found(format!(
                "no such revision: {}. A revision may be HEAD, a branch, a tag, a changeset id, or an \
                 unambiguous prefix of one.",
                r
            ))
        })?,
        None => {
            let branch = crate::store::current_branch(&conn)?;
            crate::store::branch_head(&conn, &branch)?
                .ok_or_else(|| Error::not_found(format!("branch {} has no changesets yet", branch)))?
        }
    };
    // The changeset's own time, which is what `git archive` puts in every header: a tar whose mtimes
    // were the moment of archiving would make two archives of the same revision differ.
    let mtime: i64 = conn
        .query_row(
            "SELECT created_at FROM changesets WHERE id = ?1",
            rusqlite::params![head],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut tree: Vec<(String, String)> =
        crate::store::tree_at(&conn, &head)?.into_iter().collect();
    tree.sort_by(|a, b| a.0.cmp(&b.0));

    let sink: Box<dyn Write> = match output {
        Some(path) => Box::new(
            std::fs::File::create(path)
                .map_err(|e| bad(format!("cannot write {}: {}", path, e)))?,
        ),
        None => Box::new(std::io::stdout().lock()),
    };
    let mut sink = std::io::BufWriter::new(sink);

    for (path, hash) in &tree {
        let data = crate::store::get_object_bytes(&conn, hash)?;
        let entry = Entry {
            path,
            data: &data,
            mtime,
        };
        write_entry(&mut sink, &entry)?;
    }
    // Two zero blocks end a tar stream, and a reader that does not see them may report a truncated
    // archive rather than a complete one.
    let zero = [0u8; BLOCK];
    sink.write_all(&zero)?;
    sink.write_all(&zero)?;
    sink.flush()?;
    Ok(())
}

/// Write one entry: header, body, and the padding to the next 512-byte boundary.
fn write_entry<W: Write>(w: &mut W, entry: &Entry<'_>) -> ZResult<()> {
    let header = header_for(entry)?;
    w.write_all(&header)?;
    w.write_all(entry.data)?;
    let pad = (BLOCK - entry.data.len() % BLOCK) % BLOCK;
    if pad > 0 {
        w.write_all(&vec![0u8; pad])?;
    }
    Ok(())
}

/// A ustar header for one entry, with the checksum a reader verifies.
fn header_for(entry: &Entry<'_>) -> ZResult<[u8; BLOCK]> {
    let mut h = [0u8; BLOCK];
    let (prefix, name) = split_ustar_path(entry.path)?;
    h[..name.len()].copy_from_slice(name.as_bytes());
    if let Some(p) = prefix {
        h[345..345 + p.len()].copy_from_slice(p.as_bytes());
    }
    put_octal(&mut h[100..108], 0o644)?;
    put_octal(&mut h[108..116], 0)?;
    put_octal(&mut h[116..124], 0)?;
    put_octal(&mut h[124..136], entry.data.len() as u64)?;
    put_octal(&mut h[136..148], entry.mtime.max(0) as u64)?;
    h[156] = b'0'; // a regular file
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");

    // The checksum field is spaces while the checksum is computed, then the sum is written into it.
    for b in &mut h[148..156] {
        *b = b' ';
    }
    let sum: u32 = h.iter().map(|b| *b as u32).sum();
    let text = format!("{:06o}\0 ", sum);
    h[148..156].copy_from_slice(text.as_bytes());
    Ok(h)
}

/// Split a path into the ustar `prefix` and `name` fields, or refuse rather than write a wrong name.
///
/// `name` holds 100 bytes and `prefix` 155. A path that does not fit either way has no representation
/// in ustar without the pax extension, and a truncated name is a file that unpacks under the wrong
/// name, which is worse than a refusal.
fn split_ustar_path(path: &str) -> ZResult<(Option<&str>, &str)> {
    if path.len() <= 100 {
        return Ok((None, path));
    }
    // The split has to be at a '/', and the suffix after it has to fit in `name`.
    let bytes = path.as_bytes();
    let mut best: Option<(Option<&str>, &str)> = None;
    for i in (0..bytes.len()).rev() {
        if bytes[i] != b'/' {
            continue;
        }
        let (prefix, name) = (&path[..i], &path[i + 1..]);
        if name.is_empty() {
            continue;
        }
        if name.len() <= 100 && prefix.len() <= 155 {
            best = Some((Some(prefix), name));
            break;
        }
    }
    best.ok_or_else(|| {
        bad(format!(
            "cannot archive {}: the path is longer than a tar header can hold (100 bytes, or 155 for \
             the prefix plus 100 for the name). Rename it, or archive a subdirectory.",
            path
        ))
    })
}

/// Write a number as tar's NUL-terminated octal in a fixed-width field.
fn put_octal(field: &mut [u8], value: u64) -> ZResult<()> {
    let width = field.len() - 1;
    let text = format!("{:0width$o}", value, width = width);
    if text.len() > width {
        return Err(bad(format!(
            "cannot archive: {} does not fit in a {} digit octal field",
            value, width
        )));
    }
    field[..width].copy_from_slice(text.as_bytes());
    field[width] = 0;
    Ok(())
}
