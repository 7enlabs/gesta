//! Chunk files: content-defined chunks stored beside the database, named by their own hash.
//!
//! A large body is split into chunks, and each chunk is stored once. Keeping the bytes in SQLite
//! rows made the store self-contained, but it also made a local clone copy every byte again: the
//! clone copies the database and hardlinks the sidecar directory, and a 64 MB binary came out as
//! 136 MB. A file per chunk is the unit that hardlinks already know how to share, and it is the same
//! layout the sidecar uses, which is why the path and write helpers are shared.
//!
//! A chunk file may hold compressed bytes; the `chunks.compressed` column says so. The name is the
//! hash of the uncompressed bytes, so compression never changes which chunks dedup.

use std::path::{Path, PathBuf};

use crate::ZResult;

/// Where the chunk directory for one repository lives.
pub fn dir(root: &Path) -> PathBuf {
    crate::repo_dir(root).join("chunks")
}

/// Path for one chunk, two levels deep for the same reason the sidecar is.
pub fn path_for(root: &Path, hash: &str) -> ZResult<PathBuf> {
    crate::store::sidecar::path_in(&dir(root), hash)
}

/// Write one chunk, atomically.
pub fn write(root: &Path, hash: &str, bytes: &[u8]) -> ZResult<PathBuf> {
    let stored = crate::store::sealed::for_store(root, bytes)?;
    crate::store::sidecar::write_in(&dir(root), hash, &stored)
}

/// Read one chunk's stored bytes, or `None` when the file is gone.
pub fn read(root: &Path, hash: &str) -> ZResult<Option<Vec<u8>>> {
    match crate::store::sidecar::read_in(&dir(root), hash) {
        Some(bytes) => Ok(Some(crate::store::sealed::from_store(bytes)?)),
        None => Ok(None),
    }
}

/// Whether the chunk file is present.
pub fn holds(root: &Path, hash: &str) -> bool {
    path_for(root, hash).map(|p| p.is_file()).unwrap_or(false)
}
