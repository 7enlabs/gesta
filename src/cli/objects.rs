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
use std::collections::HashSet;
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
    if !is_object_id(id) {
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
        return Err(bad(format!(
            "the remote sent {} bytes whose hash is {}, not {}",
            bytes.len(),
            got,
            id
        )));
    }
    store_cached_object(&root, id, &bytes)?;
    println!(
        "{} {} bytes over the wire, now in the cache",
        id,
        bytes.len()
    );
    Ok(())
}

fn is_object_id(id: &str) -> bool {
    id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit())
}

fn cached_object(root: &Path, id: &str) -> Option<Vec<u8>> {
    let bytes = fs::read(cache_path(root, id)).ok()?;
    // The cache is a copy, not a source of truth: a truncated or edited file must be fetched again.
    if crate::store::hash_bytes(&bytes) == id {
        Some(bytes)
    } else {
        None
    }
}

fn store_cached_object(root: &Path, id: &str, bytes: &[u8]) -> ZResult<()> {
    let path = cache_path(root, id);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| bad(format!("cannot create {}: {}", dir.display(), e)))?;
    }
    // Write beside the target and rename: a crash mid-write must not leave a short file that the
    // next run would serve as a cache hit.
    let tmp = path.with_extension(format!("{}.part", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| bad(format!("cannot write {}: {}", tmp.display(), e)))?;
    fs::rename(&tmp, &path).map_err(|e| bad(format!("cannot place {}: {}", path.display(), e)))?;
    Ok(())
}

/// Fetch one object, from the cache when it is valid there.
fn object_bytes(
    root: &Path,
    remote: &str,
    id: &str,
    token: Option<&str>,
) -> ZResult<(Vec<u8>, bool)> {
    if let Some(bytes) = cached_object(root, id) {
        return Ok((bytes, true));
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
    store_cached_object(root, id, &bytes)?;
    Ok((bytes, false))
}

fn safe_tree_path(rel: &str) -> ZResult<PathBuf> {
    use std::path::Component;
    let path = Path::new(rel);
    let mut out = PathBuf::new();
    for (i, part) in path.components().enumerate() {
        match part {
            Component::Normal(name) => {
                if i == 0 && (name == ".gesta" || name == ".zenforge" || name == ".git") {
                    return Err(bad(format!(
                        "the tree entry {} would write into metadata",
                        rel
                    )));
                }
                out.push(name);
            }
            _ => {
                return Err(bad(format!(
                    "the tree entry {} is not a plain relative path",
                    rel
                )))
            }
        }
    }
    if out.as_os_str().is_empty() || path.is_absolute() {
        return Err(bad(format!(
            "the tree entry {} is not a plain relative path",
            rel
        )));
    }
    Ok(out)
}

/// Resolve one tree entry inside `dest`, refusing to write through a symlink already present in
/// `dest` (a previous checkout or a prepared directory can make `dest/src` a link to elsewhere).
fn checked_target(dest: &Path, rel_path: &Path) -> ZResult<PathBuf> {
    let mut cur = dest.to_path_buf();
    for part in rel_path.components() {
        cur.push(part);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(bad(format!(
                    "refusing to write through symlink {}",
                    cur.display()
                )));
            }
        }
    }
    let target = dest.join(rel_path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| bad(format!("cannot create {}: {}", parent.display(), e)))?;
    }
    Ok(target)
}

/// Check out one revision's files through the object cache, without fetching history.
///
/// The remote answers `/v1/tree` with the same `(path, hash)` list `ls --json` prints, then each
/// missing blob is fetched by hash into `.gesta/cache/objects`. No changeset or tree object is
/// stored, so a sparse CI checkout pays for its files and not for the repository.
pub fn cmd_fetch_tree(
    rev: Option<&str>,
    prefix: Option<&str>,
    dest: Option<&str>,
    remote: Option<&str>,
    token: Option<&str>,
) -> ZResult<()> {
    let (Some(rev), Some(dest), Some(remote)) = (rev, dest, remote) else {
        return Err(bad(
            "fetch-tree needs a revision, --dest and --remote; for example `gesta fetch-tree main --path src --dest build/tree --remote http://127.0.0.1:8787`"
                .to_string(),
        ));
    };
    if rev.trim().is_empty() {
        return Err(bad(
            "fetch-tree needs a revision, not an empty one".to_string()
        ));
    }
    let dest = Path::new(dest);
    fs::create_dir_all(dest)
        .map_err(|e| bad(format!("cannot create {}: {}", dest.display(), e)))?;

    let entries = crate::transport::http::fetch_tree(remote, rev, prefix, token)?;
    let mut planned = Vec::with_capacity(entries.len());
    for (rel, hash) in entries {
        if !is_object_id(&hash) {
            return Err(bad(format!(
                "the tree entry {} has an invalid hash {}",
                rel, hash
            )));
        }
        planned.push((rel, hash));
    }
    planned.sort_by(|a, b| a.0.cmp(&b.0));
    let mut seen = HashSet::new();
    let mut paths = Vec::with_capacity(planned.len());
    for (rel, hash) in planned {
        let rel_path = safe_tree_path(&rel)?;
        if !seen.insert(rel_path.clone()) {
            return Err(bad(format!("the tree lists {} twice", rel)));
        }
        let mut ancestor = rel_path.parent();
        while let Some(p) = ancestor {
            if p.as_os_str().is_empty() {
                break;
            }
            if seen.contains(p) {
                return Err(bad(format!(
                    "the tree uses {} as both a file and a directory",
                    p.display()
                )));
            }
            ancestor = p.parent();
        }
        paths.push((rel_path, hash));
    }

    // Sorting puts a directory path before anything under it, so `seen` finds a file that clashes
    // with a later directory before a single byte is written.
    let mut wire = 0usize;
    let mut cached = 0usize;
    for (rel_path, hash) in &paths {
        let (bytes, from_cache) = object_bytes(dest, remote, hash, token)?;
        if from_cache {
            cached += 1;
        } else {
            wire += 1;
        }
        let target = checked_target(dest, rel_path)?;
        let tmp = target.with_extension(format!("{}.gesta-part", std::process::id()));
        fs::write(&tmp, &bytes)
            .map_err(|e| bad(format!("cannot write {}: {}", tmp.display(), e)))?;
        if target.exists() {
            let _ = fs::remove_file(&target);
        }
        fs::rename(&tmp, &target)
            .map_err(|e| bad(format!("cannot place {}: {}", target.display(), e)))?;
    }
    println!(
        "{} files checked out: {} objects over the wire, {} from the cache",
        paths.len(),
        wire,
        cached
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_paths_must_stay_inside_dest() {
        assert_eq!(
            safe_tree_path("src/a.rs").unwrap(),
            PathBuf::from("src/a.rs")
        );
        for bad in [
            "",
            "/etc/passwd",
            "../a.rs",
            "src/../../a.rs",
            "./a.rs",
            ".gesta/cache/x",
            ".git/config",
            ".zenforge/db",
        ] {
            assert!(safe_tree_path(bad).is_err(), "{:?} was accepted", bad);
        }
    }

    #[test]
    fn checked_target_creates_missing_parents() {
        let root = std::env::temp_dir().join(format!("gesta-ftree-parents-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let target = checked_target(&root, Path::new("a/b/c.txt")).unwrap();
        assert!(target.parent().unwrap().is_dir());
        assert_eq!(target, root.join("a/b/c.txt"));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn checked_target_refuses_a_symlinked_component_in_dest() {
        let root = std::env::temp_dir().join(format!("gesta-ftree-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dest = root.join("dest");
        let outside = root.join("outside");
        fs::create_dir_all(&dest).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("src")).unwrap();
        let err = checked_target(&dest, Path::new("src/a.txt"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "err: {err}");
        assert!(!outside.join("a.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
