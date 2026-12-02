//! Fetching one object through a cache, instead of a whole bundle.
//!
//! A bundle is the unit a clone needs and the wrong unit for a reader: it carries every object the
//! branch reaches, so asking for one file out of a binary-heavy repository costs the repository. An
//! object is addressed by the hash of its bytes, immutable once stored, and therefore the one thing
//! that can be cached forever without a version check.
//!
//! The cache lives at `.gesta/cache/objects/<id>`, outside the store: it is a copy of what the
//! remote already has, so losing it costs a download and nothing else. Every fetch is checked
//! against the hash that named it, because a cache that stores whatever arrived is a cache that
//! spreads a corrupted object.

use super::*;
use std::path::PathBuf;

/// The path an object is cached at, created if the directory is missing.
fn cache_path(root: &Path, id: &str) -> PathBuf {
    repo_dir(root).join("cache").join("objects").join(id)
}

/// Fetch `id` from `remote`, from the cache when it is there.
///
/// Both arguments are optional at the parser so a caller that leaves one out gets a sentence naming
/// the shape (`bench/refusals.py` insists on it), rather than clap's list of missing tokens.
pub fn cmd_fetch_object(
    id: Option<&str>,
    remote: Option<&str>,
    token: Option<&str>,
) -> ZResult<()> {
    let (Some(id), Some(remote)) = (id, remote) else {
        return Err(bad(
            "fetch-object needs an object id and a remote; for example `gesta fetch-object <id> --remote http://127.0.0.1:8787`"
                .to_string(),
        ));
    };
    if id.len() != 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(bad(
            "an object id is 64 hex characters; the id of a file is the hash of its contents"
                .to_string(),
        ));
    }
    let (root, _conn) = open_repo()?;
    let path = cache_path(&root, id);
    if let Ok(meta) = fs::metadata(&path) {
        println!("{} {} bytes from the cache", id, meta.len());
        return Ok(());
    }

    let bytes = crate::transport::http::fetch_object(remote, id, token)?;
    let got = crate::store::hash_bytes(&bytes);
    if got != id {
        // A remote that answers the wrong bytes for a hash is either broken or hostile, and either
        // way this is the one place that can tell.
        return Err(bad(format!(
            "the remote sent {} bytes whose hash is {}, not {}",
            bytes.len(),
            got,
            id
        )));
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| bad(format!("cannot create {}: {}", dir.display(), e)))?;
    }
    // Write beside the target and rename: a crash mid-write must not leave a short file that the
    // next run would serve as a cache hit.
    let tmp = path.with_extension("part");
    fs::write(&tmp, &bytes).map_err(|e| bad(format!("cannot write {}: {}", tmp.display(), e)))?;
    fs::rename(&tmp, &path).map_err(|e| bad(format!("cannot place {}: {}", path.display(), e)))?;
    println!(
        "{} {} bytes over the wire, now in the cache",
        id,
        bytes.len()
    );
    Ok(())
}
