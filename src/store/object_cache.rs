//! On-disk cache for objects fetched by hash.
//!
//! The cache lives under `.gesta/cache/objects/<id>`, outside the SQLite store. An object is
//! immutable once named by the hash of its bytes, so a cached copy never needs revalidation; a
//! corrupted file is re-fetched instead of served.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{bad, ZResult};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn cache_path(root: &Path, id: &str) -> PathBuf {
    crate::repo_dir(root).join("cache").join("objects").join(id)
}

/// Read an object from the cache when the bytes still match its id.
pub fn cached(root: &Path, id: &str) -> Option<Vec<u8>> {
    let bytes = fs::read(cache_path(root, id)).ok()?;
    if crate::store::hash_bytes(&bytes) == id {
        Some(bytes)
    } else {
        None
    }
}

/// Write an object into the cache atomically.
pub fn store(root: &Path, id: &str, bytes: &[u8]) -> ZResult<()> {
    let path = cache_path(root, id);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| bad(format!("cannot create {}: {}", dir.display(), e)))?;
    }
    // Write beside the target and rename: a crash mid-write must not leave a short file that the
    // next run would serve as a cache hit. The suffix is unique per call, not per process: two NFS
    // reads can fetch the same object at once and must not rename each other's temporary away.
    let tmp = path.with_extension(format!(
        "{}.{}.part",
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, bytes).map_err(|e| bad(format!("cannot write {}: {}", tmp.display(), e)))?;
    fs::rename(&tmp, &path).map_err(|e| bad(format!("cannot place {}: {}", path.display(), e)))?;
    Ok(())
}

/// Fetch one object, from the cache when it is valid there, otherwise from `remote`.
///
/// The boolean is true when the bytes came from the cache and no request was made.
pub fn fetch(root: &Path, remote: &str, id: &str, token: Option<&str>) -> ZResult<(Vec<u8>, bool)> {
    if let Some(bytes) = cached(root, id) {
        return Ok((bytes, true));
    }
    let bytes = crate::transport::http::fetch_object(remote, id, token)?;
    let got = crate::store::hash_bytes(&bytes);
    if got != id {
        return Err(bad(format!(
            "the remote sent {} bytes whose hash is {}, not {}",
            bytes.len(),
            got,
            id
        )));
    }
    store(root, id, &bytes)?;
    Ok((bytes, false))
}
