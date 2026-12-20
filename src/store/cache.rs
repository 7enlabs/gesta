//! Working-tree scan with a stat cache.
//!
//! Hashing every file on every `status` costs disk I/O and CPU proportional to
//! the size of the tree, which dominates once a repository holds tens of
//! thousands of files. git avoids this by keeping `(size, mtime)` per path in its
//! index and only re-reading files whose stat changed; this does the same in a
//! `worktree_cache` table.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use rustc_hash::FxHashMap;

use rusqlite::params;
use rusqlite::Connection;
use rusqlite::OptionalExtension;

use crate::store::hash_content;
use crate::store::walk::{read_file, IgnoreRules, ReadOutcome};
use crate::ZResult;
use std::fs;

/// Files whose mtime is younger than this are re-read rather than trusted.
/// Two seconds covers filesystem timestamp granularity plus the clock skew of a
/// writer that opened the file just before touching it.
const RACY_WINDOW_NS: i64 = 2_000_000_000;

/// One file in the working tree.
pub struct ScannedFile {
    pub rel: String,
    pub hash: String,
    pub content: String,
    /// The git mode this file carries: `100644`, `100755` for a file with the executable bit set.
    ///
    /// A mode is not content. A script that is executable and the same script without the bit are the
    /// same bytes and different trees, and a store that only records content silently turns every
    /// executable into a plain file on the way out. Borrowed for the common modes because a scan of
    /// 100,000 files otherwise makes 100,000 six-byte heap allocations of the same string.
    pub mode: Cow<'static, str>,
}

/// Stat fields one scan needs to sort and join without moving `fs::Metadata` (128 bytes) around.
struct CompactWalk {
    rel: String,
    mtime: i64,
    size: i64,
    mode: Cow<'static, str>,
    symlink: bool,
}

impl CompactWalk {
    fn from_meta(rel: String, meta: &fs::Metadata) -> Self {
        // Nanoseconds, not seconds. Two writes inside one second with the same
        // size are indistinguishable at second resolution, and the cache would
        // then serve the first write's hash for the second write's content.
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        Self {
            rel,
            mtime,
            size: meta.len() as i64,
            mode: mode_of_cow(meta),
            symlink: meta.file_type().is_symlink(),
        }
    }
}

pub(crate) fn mode_of_cow(meta: &fs::Metadata) -> Cow<'static, str> {
    if meta.file_type().is_symlink() {
        return Cow::Borrowed("120000");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return Cow::Borrowed("100755");
        }
    }
    let _ = meta;
    Cow::Borrowed("100644")
}

/// The git mode for a path, from its own metadata.
///
/// Windows has no executable bit, so a checkout there reports `100644` for everything and the bit is
/// whatever git recorded. That is why the mode is read where the format knows about it (import) and
/// carried as data everywhere else, rather than recomputed from the filesystem on the way out.
pub(crate) fn mode_of(meta: &fs::Metadata) -> String {
    if meta.file_type().is_symlink() {
        return "120000".into();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return "100755".into();
        }
    }
    let _ = meta;
    "100644".into()
}

pub struct ScanResult {
    pub files: Vec<ScannedFile>,
    /// Paths that are binary or otherwise not valid UTF-8.
    /// Paths whose stat did not match the cache and had to be re-read.
    pub rehashed: usize,
    /// Files that could not be read at all, with the reason.
    pub unreadable: Vec<String>,
    /// Paths served straight from the cache.
    pub cached: usize,
    /// Convention directories the walk stepped over, so a caller can say what it did not look in.
    /// A `status` that reports a tree clean while a populated `build/` sits on disk is telling the
    /// truth about what it walked and a lie about what is there.
    pub skipped_dirs: Vec<String>,
}

/// Hash one path whose stat the journal says may have changed, with the same rules the full scan
/// applies: a text file goes through its attribute plan, a binary or symlink through the streaming
/// path. `Err` is the reason it could not be read.
fn dirty_file_hash(
    rel: &str,
    meta: &std::fs::Metadata,
    attrs: &crate::support::attributes::Rules,
    root: &Path,
) -> Result<String, String> {
    let plan = crate::support::attributes::plan_for(attrs, rel);
    let path = root.join(rel);
    match read_file(&path) {
        ReadOutcome::Text(content) => {
            if plan.normalise && !meta.file_type().is_symlink() {
                match String::from_utf8(plan.stored(content.as_bytes())) {
                    Ok(s) => Ok(hash_content(&s)),
                    Err(_) => Ok(hash_content(&content)),
                }
            } else {
                Ok(hash_content(&content))
            }
        }
        ReadOutcome::Binary => {
            let link = std::fs::symlink_metadata(&path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if link {
                crate::store::walk::read_bytes(&path)
                    .map(|bytes| crate::store::hash_bytes(&bytes))
                    .map_err(|e| e.to_string())
            } else {
                crate::store::hash_file(&path).map_err(|e| e.to_string())
            }
        }
        ReadOutcome::Unreadable(e) => Err(e.to_string()),
    }
}

/// A scan that only looks at the paths a watcher named.
///
/// The cache is the full tree from the last scan; a dirty path is re-stated and re-hashed, a path that
/// vanished is dropped with its children. `None` means the answer cannot be trusted from the journal
/// alone - a directory event, whose children may have been created before its watch was added - and
/// the caller must do the full scan.
///
/// This is the path a running `gesta watch` enables: `status` reads 100,000 cache rows and the couple
/// of paths that changed, instead of walking and stating the tree.
pub fn scan_with_dirty(
    conn: &Connection,
    root: &Path,
    rules: &IgnoreRules,
    attrs: &crate::support::attributes::Rules,
    dirty: &[String],
) -> ZResult<Option<ScanResult>> {
    if let Some(base) = load_cache_packed(conn)? {
        return scan_dirty_packed(conn, root, rules, attrs, dirty, base);
    }
    let mut known: FxHashMap<String, (i64, i64, String)> = load_cache(conn)?;
    let mut pending: Vec<(String, i64, i64, String)> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut unreadable: Vec<String> = Vec::new();
    let mut modes: FxHashMap<String, String> = FxHashMap::default();
    let mut rehashed = 0usize;
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let excluded = crate::store::walk::excluded_paths(conn, root);
    let descend_conventions = crate::repo_dir(root).join("track-conventions").exists();

    for rel in dirty {
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.split('/').any(|c| c == ".." || c == ".gesta")
        {
            return Ok(None);
        }
        let abs = root.join(rel);
        let meta = match std::fs::symlink_metadata(&abs) {
            Ok(m) => m,
            Err(_) => {
                removed.push(rel.clone());
                continue;
            }
        };
        if meta.is_dir() {
            // A directory's children are not in the journal: the watch on it was added after some
            // of them were created. Rescan just this subtree and refresh the cache entries; files
            // outside it keep their cached hashes.
            let walked = match crate::store::walk::scan_subtree(
                root,
                rel,
                rules,
                &excluded,
                descend_conventions,
            ) {
                Ok(files) => files,
                Err(_) => return Ok(None),
            };
            let prefix = format!("{}/", rel);
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (child, child_meta) in walked {
                seen.insert(child.clone());
                let mtime = child_meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as i64)
                    .unwrap_or(0);
                let size = child_meta.len() as i64;
                let symlink = child_meta.file_type().is_symlink();
                if let Some((cm, cs, _)) = known.get(&child) {
                    let young = now_ns.saturating_sub(mtime) < RACY_WINDOW_NS;
                    if *cm == mtime && *cs == size && !young && !symlink {
                        modes.insert(child.clone(), mode_of(&child_meta));
                        continue;
                    }
                }
                match dirty_file_hash(&child, &child_meta, attrs, root) {
                    Ok(hash) => {
                        known.insert(child.clone(), (mtime, size, hash.clone()));
                        pending.push((child.clone(), mtime, size, hash));
                        modes.insert(child.clone(), mode_of(&child_meta));
                        rehashed += 1;
                    }
                    Err(e) => unreadable.push(format!("{}: {}", child, e)),
                }
            }
            let stale: Vec<String> = known
                .keys()
                .filter(|k| k.starts_with(&prefix) && !seen.contains(*k))
                .cloned()
                .collect();
            for path in stale {
                known.remove(&path);
                removed.push(path);
            }
            continue;
        }
        if rules.is_ignored(rel, false) {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let size = meta.len() as i64;
        match dirty_file_hash(rel, &meta, attrs, root) {
            Ok(hash) => {
                known.insert(rel.clone(), (mtime, size, hash.clone()));
                pending.push((rel.clone(), mtime, size, hash));
                modes.insert(rel.clone(), mode_of(&meta));
                rehashed += 1;
            }
            Err(e) => unreadable.push(format!("{}: {}", rel, e)),
        }
    }

    if !pending.is_empty() || !removed.is_empty() {
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO worktree_cache(path, mtime, size, hash, cache_version)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(path) DO UPDATE SET mtime = excluded.mtime,
                                                 size = excluded.size,
                                                 hash = excluded.hash,
                                                 cache_version = excluded.cache_version",
            )?;
            for (rel, m, sz, h) in &pending {
                stmt.execute(params![rel, m, sz, cache_hash(h), CACHE_VERSION])?;
            }
            let mut del = tx.prepare(
                "DELETE FROM worktree_cache
                 WHERE path = ?1 OR substr(path, 1, length(?1) + 1) = ?1 || '/'",
            )?;
            for rel in &removed {
                del.execute(params![rel])?;
            }
        }
        tx.execute("DELETE FROM cache_pack", [])?;
        tx.execute("DELETE FROM cache_patch", [])?;
        tx.commit()?;
    }
    for rel in &removed {
        known.remove(rel);
        let prefix = format!("{}/", rel);
        known.retain(|k, _| !k.starts_with(&prefix));
    }

    let mut files: Vec<ScannedFile> = known
        .into_iter()
        .map(|(rel, (_, _, hash))| ScannedFile {
            mode: modes
                .get(&rel)
                .map(|m| Cow::Owned(m.clone()))
                .unwrap_or(Cow::Borrowed("")),
            rel,
            hash,
            content: String::new(),
        })
        .collect();
    files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    let cached = files.len().saturating_sub(rehashed);
    Ok(Some(ScanResult {
        files,
        rehashed,
        unreadable,
        cached,
        skipped_dirs: Vec::new(),
    }))
}

/// A cached file's `(mtime, size, hash)`, with `None` meaning "deleted by the patch overlay".
type CacheEntry = (i64, i64, String);
type CacheOverlay = FxHashMap<String, Option<CacheEntry>>;

/// Cached hash for `path` over the packed base, then the persisted patch, then this scan's
/// in-memory changes.
fn lookup_cache(
    base: &crate::store::statpack::PackedStats,
    patch: &CacheOverlay,
    overlay: &CacheOverlay,
    path: &str,
) -> Option<CacheEntry> {
    if let Some(hit) = overlay.get(path) {
        return hit.clone();
    }
    if let Some(hit) = patch.get(path) {
        return hit.clone();
    }
    base.get(path)
        .map(|e| (e.mtime, e.size, e.hash.to_string()))
}

/// Resolve the packed base against a sparse patch and return the sorted scan files.
///
/// The base is sorted and the patch is small, so sorting only the patch and doing one merge
/// pass beats expanding the base into a 100,000-entry hash map on every watched status.
fn materialize_cache(
    base: Option<&crate::store::statpack::PackedStats>,
    updates: &CacheOverlay,
    modes: &FxHashMap<String, String>,
) -> Vec<ScannedFile> {
    let mut keys: Vec<&str> = updates.keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    let mut files = Vec::with_capacity(base.map_or(keys.len(), |b| b.len() + keys.len()));
    let emit = |files: &mut Vec<ScannedFile>, rel: &str, hash: String| {
        files.push(ScannedFile {
            mode: modes
                .get(rel)
                .map(|m| Cow::Owned(m.clone()))
                .unwrap_or(Cow::Borrowed("")),
            rel: rel.to_string(),
            hash,
            content: String::new(),
        });
    };
    let Some(base) = base else {
        for k in keys {
            if let Some(Some((_, _, hash))) = updates.get(k) {
                emit(&mut files, k, hash.clone());
            }
        }
        return files;
    };
    let mut bi = 0usize;
    let mut ki = 0usize;
    loop {
        let bp = (bi < base.len()).then(|| base.path_at(bi));
        let kp = keys.get(ki).copied();
        match (bp, kp) {
            (None, None) => break,
            (None, Some(k)) => {
                if let Some(Some((_, _, hash))) = updates.get(k) {
                    emit(&mut files, k, hash.clone());
                }
                ki += 1;
            }
            (Some(b), None) => {
                emit(&mut files, b, base.entry(bi).hash.to_string());
                bi += 1;
            }
            (Some(b), Some(k)) => match b.cmp(k) {
                std::cmp::Ordering::Less => {
                    emit(&mut files, b, base.entry(bi).hash.to_string());
                    bi += 1;
                }
                std::cmp::Ordering::Greater => {
                    if let Some(Some((_, _, hash))) = updates.get(k) {
                        emit(&mut files, k, hash.clone());
                    }
                    ki += 1;
                }
                std::cmp::Ordering::Equal => {
                    if let Some(Some((_, _, hash))) = updates.get(k) {
                        emit(&mut files, k, hash.clone());
                    }
                    bi += 1;
                    ki += 1;
                }
            },
        }
    }
    files
}

fn load_cache_patch(conn: &Connection) -> ZResult<CacheOverlay> {
    let mut out = CacheOverlay::default();
    let mut stmt = conn.prepare(
        "SELECT path, mtime, size, hash, deleted FROM cache_patch WHERE cache_version = ?1",
    )?;
    let rows = stmt.query_map([CACHE_VERSION], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Vec<u8>>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    for row in rows {
        let (path, mtime, size, hash, deleted) = row?;
        if deleted != 0 {
            out.insert(path, None);
        } else {
            out.insert(path, Some((mtime, size, hex::encode(hash))));
        }
    }
    Ok(out)
}

fn mask_base_prefix(
    base: &crate::store::statpack::PackedStats,
    patch: &CacheOverlay,
    overlay: &mut CacheOverlay,
    removed: &mut Vec<String>,
    prefix: &str,
) {
    let start = base.lower_bound(prefix);
    for i in start..base.len() {
        let p = base.path_at(i);
        if !p.starts_with(prefix) {
            break;
        }
        removed.push(p.to_string());
        overlay.insert(p.to_string(), None);
    }
    let candidates: Vec<String> = patch
        .iter()
        .filter(|(k, v)| k.starts_with(prefix) && v.is_some())
        .map(|(k, _)| k.clone())
        .chain(
            overlay
                .iter()
                .filter(|(k, v)| k.starts_with(prefix) && v.is_some())
                .map(|(k, _)| k.clone())
                .collect::<Vec<_>>(),
        )
        .collect();
    for p in candidates {
        removed.push(p.clone());
        overlay.insert(p, None);
    }
}

/// Dirty scan against a packed base. The base blob and `worktree_cache` rows stay untouched;
/// only touched paths are written to `cache_patch`, so an edit does not rewrite 10 MB of blob
/// or force the next status back to loading 100,000 rows.
fn scan_dirty_packed(
    conn: &Connection,
    root: &Path,
    rules: &IgnoreRules,
    attrs: &crate::support::attributes::Rules,
    dirty: &[String],
    base: crate::store::statpack::PackedStats,
) -> ZResult<Option<ScanResult>> {
    let t0 = std::time::Instant::now();
    let mut patch = load_cache_patch(conn)?;
    // ponytail: the patch is a sorted-row read per status; cap it at a quarter of the base so a
    // long-lived watcher editing most of the tree falls back to one full scan that rebuilds the
    // blob. Upgrade to compaction in place if patch reads ever show up in profiles below this.
    if patch.len() > (base.len() / 4).max(1024) {
        return Ok(None);
    }
    if dirty.is_empty() {
        let empty = FxHashMap::default();
        let files = materialize_cache(Some(&base), &patch, &empty);
        let cached = files.len();
        if std::env::var_os("GESTA_PROFILE").is_some() {
            eprintln!(
                "[p] dirty packed scan {} ms, {} rows, patch={}",
                t0.elapsed().as_millis(),
                cached,
                patch.len()
            );
        }
        return Ok(Some(ScanResult {
            files,
            rehashed: 0,
            unreadable: Vec::new(),
            cached,
            skipped_dirs: Vec::new(),
        }));
    }

    let mut overlay: CacheOverlay = CacheOverlay::default();
    let mut pending: Vec<(String, i64, i64, String)> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut unreadable: Vec<String> = Vec::new();
    let mut modes: FxHashMap<String, String> = FxHashMap::default();
    let mut rehashed = 0usize;
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let excluded = crate::store::walk::excluded_paths(conn, root);
    let descend_conventions = crate::repo_dir(root).join("track-conventions").exists();

    for rel in dirty {
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.split('/').any(|c| c == ".." || c == ".gesta")
        {
            return Ok(None);
        }
        let abs = root.join(rel);
        let meta = match std::fs::symlink_metadata(&abs) {
            Ok(m) => m,
            Err(_) => {
                let prefix = format!("{}/", rel);
                removed.push(rel.clone());
                overlay.insert(rel.clone(), None);
                mask_base_prefix(&base, &patch, &mut overlay, &mut removed, &prefix);
                continue;
            }
        };
        if meta.is_dir() {
            let walked = match crate::store::walk::scan_subtree(
                root,
                rel,
                rules,
                &excluded,
                descend_conventions,
            ) {
                Ok(files) => files,
                Err(_) => return Ok(None),
            };
            let prefix = format!("{}/", rel);
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (child, child_meta) in walked {
                seen.insert(child.clone());
                let mtime = child_meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as i64)
                    .unwrap_or(0);
                let size = child_meta.len() as i64;
                let symlink = child_meta.file_type().is_symlink();
                if let Some((cm, cs, _)) = lookup_cache(&base, &patch, &overlay, &child) {
                    let young = now_ns.saturating_sub(mtime) < RACY_WINDOW_NS;
                    if cm == mtime && cs == size && !young && !symlink {
                        modes.insert(child.clone(), mode_of(&child_meta));
                        continue;
                    }
                }
                match dirty_file_hash(&child, &child_meta, attrs, root) {
                    Ok(hash) => {
                        overlay.insert(child.clone(), Some((mtime, size, hash.clone())));
                        pending.push((child.clone(), mtime, size, hash));
                        modes.insert(child.clone(), mode_of(&child_meta));
                        rehashed += 1;
                    }
                    Err(e) => unreadable.push(format!("{}: {}", child, e)),
                }
            }
            // Mask every base or patch path under this directory that the rescan did not see.
            let mut stale: Vec<String> = Vec::new();
            let start = base.lower_bound(&prefix);
            for i in start..base.len() {
                let p = base.path_at(i);
                if !p.starts_with(&prefix) {
                    break;
                }
                if !seen.contains(p) {
                    stale.push(p.to_string());
                }
            }
            for (k, v) in patch.iter() {
                if k.starts_with(&prefix) && v.is_some() && !seen.contains(k) {
                    stale.push(k.clone());
                }
            }
            for (k, v) in overlay.iter() {
                if k.starts_with(&prefix) && v.is_some() && !seen.contains(k) {
                    stale.push(k.clone());
                }
            }
            for path in stale {
                removed.push(path.clone());
                overlay.insert(path, None);
            }
            continue;
        }
        if rules.is_ignored(rel, false) {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let size = meta.len() as i64;
        match dirty_file_hash(rel, &meta, attrs, root) {
            Ok(hash) => {
                overlay.insert(rel.clone(), Some((mtime, size, hash.clone())));
                pending.push((rel.clone(), mtime, size, hash));
                modes.insert(rel.clone(), mode_of(&meta));
                rehashed += 1;
            }
            Err(e) => unreadable.push(format!("{}: {}", rel, e)),
        }
    }

    if !pending.is_empty() || !removed.is_empty() {
        let tx = conn.unchecked_transaction()?;
        {
            let mut upsert = tx.prepare(
                "INSERT INTO cache_patch(path, mtime, size, hash, cache_version, deleted)
                 VALUES(?1, ?2, ?3, ?4, ?5, 0)
                 ON CONFLICT(path) DO UPDATE SET mtime = excluded.mtime,
                                                 size = excluded.size,
                                                 hash = excluded.hash,
                                                 cache_version = excluded.cache_version,
                                                 deleted = 0",
            )?;
            for (rel, m, sz, h) in &pending {
                upsert.execute(params![rel, m, sz, cache_hash(h), CACHE_VERSION])?;
            }
            let mut tombstone = tx.prepare(
                "INSERT INTO cache_patch(path, mtime, size, hash, cache_version, deleted)
                 VALUES(?1, 0, 0, X'', ?2, 1)
                 ON CONFLICT(path) DO UPDATE SET cache_version = excluded.cache_version,
                                                 deleted = 1",
            )?;
            for rel in &removed {
                tombstone.execute(params![rel, CACHE_VERSION])?;
            }
        }
        tx.commit()?;
    }
    for (k, v) in overlay {
        patch.insert(k, v);
    }
    let files = materialize_cache(Some(&base), &patch, &modes);
    let cached = files.len().saturating_sub(rehashed);
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] dirty packed scan {} ms, {} rows, dirty={}, rehashed={}, patch={}",
            t0.elapsed().as_millis(),
            files.len(),
            dirty.len(),
            rehashed,
            patch.len()
        );
    }
    Ok(Some(ScanResult {
        files,
        rehashed,
        unreadable,
        cached,
        skipped_dirs: Vec::new(),
    }))
}

/// The rule that produced the hashes in `worktree_cache`.
///
/// Bump this when the hash algorithm changes in any way - content normalisation, line endings, the
/// prefix that goes into the digest. Rows stamped with another value are ignored, so a store written
/// by an older rule re-scans once instead of serving claims nobody can attribute.
///
/// This is not a schema version and not a performance knob. It is the answer to "which rule said this
/// hash is right", which the row cannot otherwise carry.
const CACHE_VERSION: i64 = 1;

/// Scan the working tree, reusing cached hashes where the stat is unchanged.
///
/// A cache hit needs `(size, mtime)` to match what was recorded last time. That
/// is the same rule git uses: it is not perfect (a file can change within the
/// same second and keep its size), but `status` is allowed to be as good as git's
/// and the content hash is verified the moment a changeset is created.
pub fn scan_with_cache(
    conn: &Connection,
    root: &Path,
    rules: &IgnoreRules,
    attrs: &crate::support::attributes::Rules,
) -> ZResult<ScanResult> {
    scan_with_cache_paths(conn, root, rules, attrs, &[])
}

/// Scan with explicit paths, so a path inside a convention directory can be reached without turning
/// convention traversal on for the whole tree.
pub fn scan_with_cache_paths(
    conn: &Connection,
    root: &Path,
    rules: &IgnoreRules,
    attrs: &crate::support::attributes::Rules,
    paths: &[String],
) -> ZResult<ScanResult> {
    scan_with_cache_opts_paths(conn, root, rules, attrs, false, paths)
}

/// The same scan, told whether to descend into convention directories.
///
/// `clean --ignored` says it means every untracked file, and a `build/` that `status` never reads
/// would otherwise be a directory the flag silently cannot reach.
pub fn scan_with_cache_opts(
    conn: &Connection,
    root: &Path,
    rules: &IgnoreRules,
    attrs: &crate::support::attributes::Rules,
    descend_conventions: bool,
) -> ZResult<ScanResult> {
    scan_with_cache_opts_paths(conn, root, rules, attrs, descend_conventions, &[])
}

fn scan_with_cache_opts_paths(
    conn: &Connection,
    root: &Path,
    rules: &IgnoreRules,
    attrs: &crate::support::attributes::Rules,
    descend_conventions: bool,
    descend_paths: &[String],
) -> ZResult<ScanResult> {
    let t_all0 = std::time::Instant::now();
    let t_load0 = std::time::Instant::now();
    // The cache read and the worktree walk touch different things and both cost 48-75 ms at 100,000
    // files. The cache lives in SQLite, the walk in the filesystem, so run the read on its own
    // connection while this thread walks; the join is then the slower of the two rather than their
    // sum. A second connection is opened only when the database path is known; otherwise this stays
    // sequential.
    let cache_loader = conn.path().map(std::path::PathBuf::from).map(|db| {
        std::thread::spawn(move || -> Result<Known, String> {
            let c = rusqlite::Connection::open(&db).map_err(|e| e.to_string())?;
            load_known(&c).map_err(|e| e.to_string())
        })
    });
    // The vector is sized after the cache loader joins; see below.

    let mut rehashed = 0usize;
    let mut cached = 0usize;
    let mut unreadable: Vec<String> = Vec::new();
    // Cache rows are written in one batch at the end. Remembering each file
    // separately meant one transaction per file, and on 2000 files that was the
    // difference between a 5 ms scan and a 27 ms one.
    let mut pending_writes: Vec<(String, i64, i64, String)> = Vec::new();

    // Read the clock once. Asking for it per file turned a cheap comparison into
    // a syscall for every path in the tree.
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);

    // Subrepository checkouts are excluded before the walk, so their files are
    // never recorded in this repository's cache either.
    // A submodule checkout holds another repository's files and must never be recorded as
    // this repository's own. Both kinds of pointer are excluded here so the walk has one list.
    let excluded = crate::store::walk::excluded_paths(conn, root);
    // A repository may keep source inside a directory this tool treats as a convention (`build/`,
    // `dist/`, `target/`). Git has no such list: it tracks whatever is not ignored. The escape hatch
    // is a file rather than a flag, because the answer belongs to the repository and not to the
    // command: `.gesta/track-conventions` present means the walk descends into all of them.
    let descend_conventions =
        descend_conventions || crate::repo_dir(root).join("track-conventions").exists();
    let scope = crate::store::sparse::SparseScope::load(conn)?;
    // A named path wins over the scope. The scope exists to skip work nobody asked for, and
    // `--path` is somebody asking for one file by name: applying both meant
    // `changeset create x --path a.txt` answered "nothing to snapshot" over an edited file the
    // caller had named, with no way forward but `sparse clear`.
    let sparse = if descend_paths.is_empty() {
        (!scope.is_empty()).then_some(&scope)
    } else {
        None
    };
    let (walked, skipped_dirs) = if descend_conventions {
        crate::store::walk::scan_files_all(root, rules, &excluded)?
    } else if descend_paths.is_empty() {
        match sparse {
            Some(scope) => crate::store::walk::scan_files_inner(
                root,
                rules,
                &excluded,
                false,
                &[],
                Some(scope),
            )?,
            None => crate::store::walk::scan_files_counting_skips(root, rules, &excluded)?,
        }
    } else {
        crate::store::walk::scan_files_counting_skips_scoped(root, rules, &excluded, descend_paths)?
    };
    // Sorted before the join, not after it: the packed cache is a cursor that only moves forward, so
    // the scan has to ask it in path order. The sort at the end of the scan still runs and now finds
    // an ordered slice, which is the cheapest case it has.
    let mut walked: Vec<CompactWalk> = walked
        .into_iter()
        .map(|(rel, meta)| CompactWalk::from_meta(rel, &meta))
        .collect();
    let t_sortw0 = std::time::Instant::now();
    walked.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    let ms_sort_walk = t_sortw0.elapsed().as_millis();
    let mut known: Known = match cache_loader {
        Some(handle) => match handle.join() {
            Ok(Ok(known)) => known,
            _ => load_known(conn)?,
        },
        None => load_known(conn)?,
    };
    let known_was_packed = matches!(known, Known::Packed(_));
    let ms_load = t_load0.elapsed().as_millis();
    let known_len = known.len();
    let mut files = Vec::with_capacity(known_len.max(64));
    for walked_file in walked {
        let CompactWalk {
            rel,
            mtime,
            size,
            mode,
            symlink,
        } = walked_file;

        if sparse.is_some_and(|scope| !scope.contains(&rel)) {
            // Out-of-scope paths may be absent in a sparse checkout. Preserve their stat-cache rows
            // so widening or clearing the scope can reuse them; they are not scan results or stale.
            continue;
        }
        // Borrowed, not taken. Removing the row to hand its hash over measured 5 ms slower over 15
        // interleaved runs, because `remove` costs more than `get` plus a clone of forty bytes. The
        // clone stays.
        if let Some((cm, cs, ch)) = known.get(&rel) {
            if cm == mtime && cs == size {
                // Racy case, the same one git guards against. A file written moments ago can be
                // written again without the stat changing in a way the next scan would see, if both
                // writes land inside the filesystem's timestamp resolution. Such a file is re-read
                // instead of trusted. Once it is a couple of seconds old the stat is stable and the
                // fast path applies.
                let young = now_ns.saturating_sub(mtime) < RACY_WINDOW_NS;
                if !young && !symlink {
                    // The stat matches, so the recorded hash is the answer and the file is never
                    // opened. Reading it anyway made the cache worthless: a 2000 file status read all
                    // 2000 files.
                    cached += 1;
                    files.push(ScannedFile {
                        rel,
                        hash: ch,
                        content: String::new(),
                        mode,
                    });
                    continue;
                }
            }
        }

        // The plan is per path and constant for the life of the scan, so it is computed once here
        // rather than at every place that reads a body. The hash has to be taken over the bytes the
        // object will hold, or a checkout with CRLF endings records a hash that no object matches.
        let plan = crate::support::attributes::plan_for(attrs, &rel);

        // Only a file that has to be read needs an absolute path. Building one per entry cost an
        // allocation for every cache hit, which is the common case.
        let path = root.join(&rel);
        match read_file(&path) {
            ReadOutcome::Text(content) => {
                let content = if plan.normalise && !symlink {
                    match String::from_utf8(plan.stored(content.as_bytes())) {
                        Ok(s) => s,
                        // Normalising never changes bytes for a body that parsed as UTF-8, so this
                        // is unreachable rather than a case to handle. Keeping the original is the
                        // safe answer if it ever is reached.
                        Err(_) => content,
                    }
                } else {
                    content
                };
                // A scan reads a file to learn its hash; it does not write one. Storing an object
                // here made every read path (`status`, `grep`, `diff`) pay for a write and a
                // delta-base search, which is work only a commit owes. The object is written by
                // `put_object_for` at commit time, and that is where a base is chosen.
                let hash = hash_content(&content);
                rehashed += 1;
                pending_writes.push((rel.clone(), mtime, size, hash.clone()));
                files.push(ScannedFile {
                    rel,
                    hash,
                    content,
                    mode,
                });
            }
            ReadOutcome::Binary => {
                // Binary files are stored as raw bytes, no compression, no delta. Hashing and
                // storing both stream, so a large asset costs one block buffer rather than its own
                // size twice: this path used to read the whole file, and a 256 MB binary made
                // `status` resident at 263 MB.
                //
                // A symlink is the exception. Its content is its target name, which `read_bytes`
                // returns without following the link, and the streaming path cannot produce:
                // opening the path follows the link, and a target that does not exist - a dangling
                // link, or a name that is not valid UTF-8 - would fail the read entirely. A target
                // name is also tiny, so there is nothing to gain by streaming it.
                let link = std::fs::symlink_metadata(&path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                let hash = if link {
                    match crate::store::walk::read_bytes(&path) {
                        Ok(bytes) => {
                            let h = crate::store::hash_bytes(&bytes);
                            // Do NOT write the object here. A scan is a read path; the object
                            // will be written by the caller that needs it (e.g., changeset create).
                            h
                        }
                        Err(e) => {
                            unreadable.push(format!("{}: {}", rel, e));
                            continue;
                        }
                    }
                } else {
                    let h = match crate::store::hash_file(&path) {
                        Ok(h) => h,
                        Err(e) => {
                            unreadable.push(format!("{}: {}", rel, e));
                            continue;
                        }
                    };
                    // Do NOT write the object here. A scan is a read path; the object will be
                    // written by the caller that needs it (e.g., changeset create).
                    h
                };
                pending_writes.push((rel.clone(), mtime, size, hash.clone()));
                // Binary files have no text content in the scan result.
                files.push(ScannedFile {
                    rel,
                    hash,
                    content: String::new(),
                    mode,
                });
            }
            ReadOutcome::Unreadable(e) => unreadable.push(format!("{}: {}", rel, e)),
        }
    }

    let ms_walk = t_all0.elapsed().as_millis();
    let t_w0 = std::time::Instant::now();
    if !pending_writes.is_empty() {
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO worktree_cache(path, mtime, size, hash, cache_version) VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(path) DO UPDATE SET mtime = excluded.mtime,
                                                 size = excluded.size,
                                                 hash = excluded.hash,
                                                 cache_version = excluded.cache_version",
            )?;
            for (rel, m, sz, h) in &pending_writes {
                stmt.execute(params![rel, m, sz, cache_hash(h), CACHE_VERSION])?;
            }
        }
        // The blob is deleted by whoever writes the table, in the same transaction, so a blob that
        // is present is always one that was built from the whole table.
        tx.execute("DELETE FROM cache_pack", [])?;
        tx.execute("DELETE FROM cache_patch", [])?;
        tx.commit()?;
    }
    let ms_writes = t_w0.elapsed().as_millis();
    let rows_written = pending_writes.len();

    // Pruning uses the scan's own results: `files` holds the text paths and
    // the scanned ones, which together are every path present on
    // disk. Keeping a third copy of the same strings was pure allocation.

    // Sorted by repository path before it leaves this function. The walk returns whatever order the
    // filesystem hands back, which is hash order on ext4 and insertion order on others, so anything
    // that reads `files` positionally was reading an order the filesystem chose. Two machines with
    // identical trees could then produce different output from the same command.
    //
    // The cost is 7.2 ms on 100,003 paths against a 183 ms status, which is worth paying for a
    // contract every caller can rely on instead of one each has to remember not to depend on.
    let t_sort0 = std::time::Instant::now();
    // Unstable on purpose: two entries never share a path, so there is no equal pair whose order
    // could change. The stable merge sort moves 100,000 of these 72-byte records through a buffer;
    // the unstable pattern-defeating sort does the same compare with less memory traffic. Measured
    // on 100,000 paths: 12-13 ms against 6-7 ms, five runs each.
    files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    let ms_sort = t_sort0.elapsed().as_millis();
    // Compare against the cached paths already in memory instead of staging every live path in a
    // temp table. Measured on a 100,000 file tree: the temp table cost 69 to 73 ms of a 190 ms scan,
    // per `status`, to compare two lists that were both already loaded.
    // A scan where every cached row was hit and every live file was a hit has nothing to prune, and
    // proving it costs two comparisons instead of sorting 100,000 cached paths to compare them. Each
    // hit consumes a distinct path, so `cached == known.len()` says every row names a file on disk,
    // and `cached == files.len()` says every file on disk had a row: the two sets are equal.
    let cache_is_current = cached == known_len && cached == files.len();
    let (ms_prune, pruned) = if cache_is_current {
        (0, 0usize)
    } else {
        let t = std::time::Instant::now();
        let pruned = prune_cache(conn, &files, &mut known, sparse)?;
        (t.elapsed().as_millis(), pruned)
    };
    // A scan that wrote no row and pruned no live path has left the table equal to the tree, which is
    // the one moment a blob can be written without risking a copy that is already stale. `cached` is
    // the number of live paths that came from a row and `pruned` the rows dropped as dead, so
    // `cached + pruned == known_len` says every loaded row was accounted for. A scan that had to
    // write rows leaves the old blob deleted and lets the next one rebuild it.
    let table_matches_walk =
        pending_writes.is_empty() && cached == files.len() && cached + pruned == known_len;
    let mut ms_store = 0;
    if !known_was_packed && table_matches_walk {
        if let Known::Map(map) = &known {
            let t = std::time::Instant::now();
            store_cache_pack(conn, map)?;
            ms_store = t.elapsed().as_millis();
        }
    }
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] cache pack: packed={known_was_packed} store={ms_store} ms, sort walk {ms_sort_walk} ms"
        );
        eprintln!(
            "[p] scan: {} ms total, load_cache {} ms for {} rows, walk+hash {} ms, sort {} ms, writes {} ms for {} rows, prune {} ms, {} files ({} cached {} rehashed)",
            t_all0.elapsed().as_millis(),
            ms_load,
            known_len,
            ms_walk,
            ms_sort,
            ms_writes,
            rows_written,
            ms_prune,
            files.len(),
            cached,
            rehashed
        );
    }
    Ok(ScanResult {
        files,
        rehashed,
        cached,
        skipped_dirs,
        unreadable,
    })
}

/// The hash of a file, taken from the cache, when its stat still matches the row.
///
/// The question `status` asks about a pending changeset is "does the file on disk still have the
/// hash the snapshot recorded". Answering it by reading every file is what made `status` cost about
/// 1.3 s per pending changeset on a kernel tree: 86 thousand files, 1.6 GB, every run. The cache
/// already holds the hash of every file it has stat-ed, so a file whose size and modification time
/// are unchanged needs no read at all.
///
/// `None` means "do not trust the cache for this path", and the caller reads the file: no row, a
/// different stat, a symlink (whose target can change without the link's own stat moving), or a file
/// young enough that two writes could share one timestamp.
pub(crate) fn cached_hash_if_unchanged<S: std::hash::BuildHasher>(
    known: &HashMap<String, (i64, i64, String), S>,
    abs: &Path,
    rel: &str,
    now_ns: i64,
) -> Option<String> {
    let (cm, cs, ch) = known.get(rel)?;
    let meta = std::fs::symlink_metadata(abs).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)?;
    if mtime != *cm || meta.len() as i64 != *cs {
        return None;
    }
    if now_ns.saturating_sub(mtime) < RACY_WINDOW_NS {
        return None;
    }
    Some(ch.clone())
}

fn cache_hash(hash: &str) -> Vec<u8> {
    // The cache carries 32 bytes instead of the 64-character name. A name that is not valid hex
    // cannot come from `hash_content`, so an empty value only makes the row a cache miss.
    hex::decode(hash).unwrap_or_default()
}

/// The stat cache as the scan reads it: the packed blob when the store holds one, the rows
/// otherwise.
///
/// Both variants answer the same question, so the scan does not know which one it got. The packed
/// one is a cursor and must be asked in path order, which is why the walk is sorted before the join.
pub(crate) enum Known {
    Map(FxHashMap<String, (i64, i64, String)>),
    Packed(crate::store::statpack::PackedStats),
}

impl Known {
    fn len(&self) -> usize {
        match self {
            Known::Map(m) => m.len(),
            Known::Packed(p) => p.len(),
        }
    }

    /// The row for `path`, or `None` when the cache does not hold it.
    fn get(&mut self, path: &str) -> Option<(i64, i64, String)> {
        match self {
            Known::Map(m) => m.get(path).cloned(),
            Known::Packed(p) => p.seek(path).map(|e| (e.mtime, e.size, e.hash.to_string())),
        }
    }
}

/// The cache, from the blob when it is there and from the rows when it is not.
pub(crate) fn load_known(conn: &Connection) -> ZResult<Known> {
    if let Some(packed) = load_cache_packed(conn)? {
        return Ok(Known::Packed(packed));
    }
    Ok(Known::Map(load_cache(conn)?))
}

/// The blob, when the store holds one this build will vouch for.
fn load_cache_packed(conn: &Connection) -> ZResult<Option<crate::store::statpack::PackedStats>> {
    let t0 = std::time::Instant::now();
    let row: Option<(i64, Vec<u8>)> = match conn
        .query_row(
            "SELECT count, bytes FROM cache_pack WHERE only_row = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    {
        Ok(row) => row,
        // A store that predates the table: no blob, and the rows are the answer.
        Err(_) => return Ok(None),
    };
    let query_ms = t0.elapsed().as_millis();
    let Some((count, bytes)) = row else {
        return Ok(None);
    };
    let len = bytes.len();
    let t1 = std::time::Instant::now();
    let decoded = crate::store::statpack::PackedStats::decode(bytes);
    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] cache pack select {query_ms} ms + decode {} ms, {len} bytes",
            t1.elapsed().as_millis()
        );
    }
    match decoded {
        Some(packed) if packed.len() as i64 == count => Ok(Some(packed)),
        // A blob this build will not use is dropped, so the next scan rebuilds it instead of
        // decoding the same bytes on every run. Falling back to the rows still answers correctly.
        _ => {
            let _ = conn.execute("DELETE FROM cache_pack", []);
            let _ = conn.execute("DELETE FROM cache_patch", []);
            Ok(None)
        }
    }
}

/// Write the blob back after a scan that read the rows and wrote nothing.
///
/// That condition is the whole validity argument: the map in memory is the table, so a blob built
/// from it is a blob built from the table. Any writer deletes the blob in its own transaction, so a
/// blob that is present was never left behind by a write.
fn store_cache_pack<S: std::hash::BuildHasher>(
    conn: &Connection,
    known: &HashMap<String, (i64, i64, String), S>,
) -> ZResult<()> {
    if known.len() < crate::store::statpack::MIN_ROWS {
        return Ok(());
    }
    let mut rows: Vec<(String, i64, i64, String)> = known
        .iter()
        .map(|(p, (m, s, h))| (p.clone(), *m, *s, h.clone()))
        .collect();
    rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let blob = crate::store::statpack::PackedStats::encode(&rows);
    if blob.is_empty() {
        return Ok(());
    }
    let _ = conn.execute(
        "INSERT INTO cache_pack(only_row, count, bytes) VALUES(1, ?1, ?2)
         ON CONFLICT(only_row) DO NOTHING",
        rusqlite::params![rows.len() as i64, blob],
    );
    Ok(())
}

pub(crate) fn load_cache(conn: &Connection) -> ZResult<FxHashMap<String, (i64, i64, String)>> {
    // Reserving matters here: the map holds one entry per file and growing it by doubling rehashes
    // every string it already holds. The count is a cheap query on a table that is already in page
    // cache by the time this runs.
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM worktree_cache", [], |r| r.get(0))
        .unwrap_or(0);
    let mut out = FxHashMap::with_capacity_and_hasher(n.max(0) as usize, Default::default());
    let mut stmt = conn
        .prepare("SELECT path, mtime, size, hash FROM worktree_cache WHERE cache_version = ?1")?;
    let rows = stmt.query_map(rusqlite::params![CACHE_VERSION], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            hex::encode(r.get::<_, Vec<u8>>(3)?),
        ))
    })?;
    for r in rows {
        let (path, mtime, size, hash) = r?;
        out.insert(path, (mtime, size, hash));
    }
    Ok(out)
}

/// Drop cache rows whose paths are absent from the scan results.
///
/// Equal counts do not prove equal membership. Populate a temporary live set and
/// delete stale rows by membership, including when the two counts are equal.
fn prune_cache(
    conn: &Connection,
    files: &[ScannedFile],
    known: &mut Known,
    sparse: Option<&crate::store::sparse::SparseScope>,
) -> ZResult<usize> {
    // Delete cache rows whose path is no longer on disk, by walking two sorted lists once.
    //
    // The old body created a temp table, inserted every live path into it, deleted the rows not in
    // it, and committed - on every `status`. On a 100,000 file tree that was 69 to 73 ms of a 190 ms
    // scan, paid to compare two lists that were already in memory. A row only needs deleting when a
    // path leaves the tree, so this costs one pass and writes nothing on the common path.
    if known.len() == 0 {
        return Ok(0);
    }
    // A packed cache is expanded only here, and only when rows actually have to go: the common scan
    // prunes nothing, so it never pays for the map.
    let expanded = match known {
        Known::Packed(p) => {
            let mut map = FxHashMap::with_capacity_and_hasher(p.len(), Default::default());
            for i in 0..p.len() {
                let e = p.entry(i);
                map.insert(
                    p.path_at(i).to_string(),
                    (e.mtime, e.size, e.hash.to_string()),
                );
            }
            Some(map)
        }
        Known::Map(_) => None,
    };
    let cache: &FxHashMap<String, (i64, i64, String)> = match (&*known, &expanded) {
        (Known::Map(m), _) => m,
        (_, Some(m)) => m,
        (_, None) => return Ok(0),
    };
    let mut cached: Vec<&str> = cache.keys().map(|k| k.as_str()).collect();
    cached.sort_unstable();
    // `files` arrives sorted by path (the caller sorts before pruning), so one cursor through it
    // decides every cached path and the walk is linear in the two lengths together.
    let mut live = files.iter().map(|f| f.rel.as_str()).peekable();
    let mut stale: Vec<&str> = Vec::new();
    for path in cached {
        while let Some(next) = live.peek() {
            if *next < path {
                live.next();
            } else {
                break;
            }
        }
        if live.peek() != Some(&path) {
            if sparse.is_some_and(|scope| !scope.contains(path)) {
                continue;
            }
            stale.push(path);
        }
    }
    if stale.is_empty() {
        return Ok(0);
    }
    let dropped = stale.len();
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare("DELETE FROM worktree_cache WHERE path = ?1")?;
        for path in stale {
            stmt.execute(params![path])?;
        }
    }
    // The blob summarised the rows above, so it now describes paths that are gone. It cannot be
    // edited in place (a pack is one unit), and leaving it would keep answering `known.len()` from a
    // tree that no longer exists: the next scan would count 600 cached paths against 595 files, decide
    // the cache is stale forever, and never rebuild. Drop it in the same transaction as the rows;
    // the scan that rebuilt the rows rebuilds the blob.
    tx.execute("DELETE FROM cache_pack", [])?;
    tx.execute("DELETE FROM cache_patch", [])?;
    tx.commit()?;
    Ok(dropped)
}

/// Update one path's cache row after its content is known.
/// Record one path. Only the tests call this now; production batches its writes
/// through scan_with_cache, which needs a single transaction for the whole tree.
#[cfg(test)]
pub fn remember(conn: &Connection, root: &Path, rel: &str, hash: &str) -> ZResult<()> {
    let p = root.join(rel);
    let Ok(meta) = std::fs::metadata(&p) else {
        return Ok(());
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    conn.execute(
        "INSERT INTO worktree_cache(path, mtime, size, hash, cache_version)
         VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET mtime = excluded.mtime,
                                         size = excluded.size,
                                         hash = excluded.hash,
                                         cache_version = excluded.cache_version",
        params![
            rel,
            mtime,
            meta.len() as i64,
            cache_hash(hash),
            CACHE_VERSION
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::mem_db;
    #[cfg(unix)]
    use crate::store::walk::read_bytes;

    #[test]
    fn pruning_compares_membership_when_counts_are_equal() {
        let conn = mem_db();
        conn.execute_batch(
            "INSERT INTO worktree_cache(path, mtime, size, hash, cache_version) VALUES
             ('stale.txt', 0, 1, X'00', 1), ('keep.bin', 0, 1, X'01', 1);",
        )
        .unwrap();
        let files = vec![ScannedFile {
            rel: "new.txt".into(),
            hash: "new".into(),
            content: String::new(),
            mode: "100644".into(),
        }];
        // `known` is what the scan already loaded; the function reads it instead of the table.
        // The fixture must be visible to `load_cache`: a row without a current `cache_version` is
        // skipped there, so the whole test would pass without pruning anything.
        let loaded = load_cache(&conn).unwrap();
        assert_eq!(loaded.len(), 2, "the fixture must reach the scan");
        let known = Known::Map(loaded);
        assert_eq!(
            prune_cache(&conn, &files, &mut { known }, None).unwrap(),
            2,
            "both rows left, and the caller needs the number to tell a whole table from a patched one"
        );
        let rows = load_cache(&conn).unwrap();
        assert!(
            !rows.contains_key("stale.txt"),
            "equal counts must not retain a stale row"
        );
        assert!(
            !rows.contains_key("keep.bin"),
            "a path the scan did not report is not on disk any more, so its row goes too. Both rows \
             used to be kept only because a second, always-empty list of binary paths was passed in \
             and treated as live (#325)"
        );
        assert_eq!(
            rows.len(),
            0,
            "neither cached path is on disk, and pruning only removes rows - it does not write the \
             newly scanned one, which the scan itself does"
        );

        let known = Known::Map(load_cache(&conn).unwrap());
        prune_cache(&conn, &[], &mut { known }, None).unwrap();
        assert!(load_cache(&conn).unwrap().is_empty());
        let known = Known::Map(load_cache(&conn).unwrap());
        prune_cache(&conn, &[], &mut { known }, None).unwrap();
        assert!(load_cache(&conn).unwrap().is_empty());
    }

    #[test]
    fn a_named_path_is_read_even_when_the_sparse_scope_excludes_it() {
        // The scope answers "which files may the walk read", and a named path is the caller
        // answering that question themselves. Applying both made
        // `changeset create x --path a.txt --commit` report "nothing to snapshot: working tree
        // matches branch main" over a file that was edited and named, with no way forward but
        // `sparse clear`.
        let root = tmpdir("sparse_named_path");
        fs::create_dir_all(root.join("api")).unwrap();
        fs::write(root.join("api/keep.txt"), "keep\n").unwrap();
        fs::write(root.join("outside.txt"), "edited\n").unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let attrs = crate::support::attributes::Rules::default();
        scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        crate::store::sparse::SparseScope {
            patterns: vec!["api".into()],
        }
        .save(&conn)
        .unwrap();

        // No scope change, no named path: the scope still narrows the scan.
        let scoped = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(
            scoped
                .files
                .iter()
                .map(|f| f.rel.as_str())
                .collect::<Vec<_>>(),
            vec!["api/keep.txt"],
            "the scope must still narrow an unscoped scan"
        );

        // A named path outside the scope is read, because that is what naming it means.
        let named =
            scan_with_cache_paths(&conn, &root, &rules, &attrs, &["outside.txt".to_string()])
                .unwrap();
        // The walk may return more than the named path; the commit filters to what was named.
        // What matters is that the named file was read at all.
        assert!(
            named.files.iter().any(|f| f.rel == "outside.txt"),
            "a named path outside the sparse scope was not read: {:?}",
            named
                .files
                .iter()
                .map(|f| f.rel.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_sparse_scan_walks_only_the_scope_and_keeps_out_of_scope_cache_rows() {
        let root = tmpdir("sparse_rows");
        fs::create_dir_all(root.join("api")).unwrap();
        fs::create_dir_all(root.join("web")).unwrap();
        fs::write(root.join("api/keep.txt"), "keep\n").unwrap();
        fs::write(root.join("web/one.txt"), "one\n").unwrap();
        fs::write(root.join("web/two.txt"), "two\n").unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let attrs = crate::support::attributes::Rules::default();

        // Prime the cache over the full tree; all three paths become cached rows.
        let full = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(full.files.len(), 3);

        crate::store::sparse::SparseScope {
            patterns: vec!["api".into()],
        }
        .save(&conn)
        .unwrap();
        let sparse = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(
            sparse
                .files
                .iter()
                .map(|f| f.rel.as_str())
                .collect::<Vec<_>>(),
            vec!["api/keep.txt"],
            "the scan returns only in-scope paths"
        );
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM worktree_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 3,
            "out-of-scope cache rows must survive a sparse scan"
        );

        // Narrowing further to a path that matches nothing must not delete the cached rows either.
        crate::store::sparse::SparseScope {
            patterns: vec!["missing".into()],
        }
        .save(&conn)
        .unwrap();
        let empty = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert!(empty.files.is_empty());
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM worktree_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 3,
            "out-of-scope rows are preserved by every sparse scan"
        );

        // Clearing the scope restores the full scan from the preserved rows.
        crate::store::sparse::SparseScope::clear(&conn).unwrap();
        let clear = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(clear.files.len(), 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_scan_replaces_deleted_paths_without_retaining_cache_rows() {
        let root = tmpdir("replaced_path");
        fs::write(root.join("old.txt"), "old\n").unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let attrs = crate::support::attributes::Rules::default();
        scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        fs::remove_file(root.join("old.txt")).unwrap();
        fs::write(root.join("new.txt"), "new\n").unwrap();
        let scan = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.files[0].rel, "new.txt");
        let rows = load_cache(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows.contains_key("new.txt"));
        assert!(!rows.contains_key("old.txt"));
        fs::remove_dir_all(root).unwrap();
    }

    /// The packed cache is not a second answer: a scan over the blob reports exactly what a scan
    /// over the rows reports, before and after an edit, an addition and a deletion.
    #[test]
    fn a_packed_cache_answers_the_same_scan_as_the_rows() {
        let root = tmpdir("packed_same");
        for i in 0..600 {
            fs::write(root.join(format!("f{i:03}.txt")), format!("v{i}")).unwrap();
            // Outside the racy window, or every file on a second scan is read again by design and
            // the cache never reaches the state this test is about.
            backdate(&root.join(format!("f{i:03}.txt")), 10);
        }
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let attrs = crate::support::attributes::Rules::default();
        // The first scan fills the rows; the second finds the cache current and leaves the blob
        // behind, which is the only moment the blob is written.
        scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        let from_rows = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        let packed: i64 = conn
            .query_row("SELECT count FROM cache_pack WHERE only_row = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(packed, 600, "the second scan writes the blob");

        // One edited, one added, one deleted, then a scan that reads the cache as a blob.
        fs::write(root.join("f010.txt"), "edited").unwrap();
        fs::write(root.join("added.txt"), "added").unwrap();
        fs::remove_file(root.join("f020.txt")).unwrap();
        let from_blob = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();

        let mut rows_paths: Vec<&str> = from_rows.files.iter().map(|f| f.rel.as_str()).collect();
        rows_paths.sort_unstable();
        let mut blob_paths: Vec<&str> = from_blob.files.iter().map(|f| f.rel.as_str()).collect();
        blob_paths.sort_unstable();
        assert_eq!(rows_paths.len(), 600);
        assert_eq!(blob_paths.len(), 600, "one added and one deleted");
        assert!(blob_paths.contains(&"added.txt"));
        assert!(!blob_paths.contains(&"f020.txt"));
        let edited = from_blob
            .files
            .iter()
            .find(|f| f.rel == "f010.txt")
            .unwrap();
        let before = from_rows
            .files
            .iter()
            .find(|f| f.rel == "f010.txt")
            .unwrap();
        assert_ne!(
            edited.hash, before.hash,
            "the edit is read again, not served from the blob"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Move a file's mtime into the past so it is outside the racy window.
    fn backdate(p: &std::path::Path, secs: u64) {
        let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        f.set_modified(when).unwrap();
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("zf_cache_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    #[test]
    fn a_scan_records_links_without_reading_their_targets() {
        use std::os::unix::fs::symlink;
        let root = tmpdir("links");
        let outside = tmpdir("link_targets");
        fs::write(outside.join("secret"), "private target content\n").unwrap();
        for (name, target) in [
            ("file_link", outside.join("secret")),
            ("directory_link", outside.clone()),
            ("dangling_link", outside.join("missing")),
        ] {
            symlink(&target, root.join(name)).unwrap();
        }
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        for _ in 0..2 {
            let scan = scan_with_cache(
                &conn,
                &root,
                &rules,
                &crate::support::attributes::Rules::default(),
            )
            .unwrap();
            assert!(scan.unreadable.is_empty(), "{:?}", scan.unreadable);
            assert_eq!(
                scan.files.len(),
                3,
                "directory and dangling links must be tracked"
            );
            for file in scan.files {
                let target = fs::read_link(root.join(&file.rel)).unwrap();
                let target = target.to_str().unwrap();
                assert_eq!(file.mode, "120000");
                assert_eq!(file.content, target);
                assert_eq!(file.hash, hash_content(target));
                assert!(!file.content.contains("private target content"));
            }
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn parallel_stats_preserve_directory_and_dangling_links() {
        use std::os::unix::fs::symlink;
        let root = tmpdir("parallel_links");
        for n in 0..512 {
            fs::write(root.join(format!("file_{n}")), "ordinary\n").unwrap();
        }
        symlink("missing", root.join("dangling_link")).unwrap();
        symlink(".", root.join("directory_link")).unwrap();
        let scan = scan_with_cache(
            &mem_db(),
            &root,
            &IgnoreRules::with_defaults(&[]),
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(scan.files.len(), 514);
        for (name, target) in [("dangling_link", "missing"), ("directory_link", ".")] {
            let file = scan.files.iter().find(|file| file.rel == name).unwrap();
            assert_eq!(file.mode, "120000");
            assert_eq!(file.content, target);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn read_bytes_does_not_follow_a_link_swapped_after_lstat() {
        use std::os::unix::fs::symlink;
        use std::time::Duration;

        let root = tmpdir("link_swap");
        let target = root.join("target");
        let candidate = root.join("candidate");
        let entry = root.join("entry");
        fs::write(&target, vec![b'x'; 32 * 1024 * 1024]).unwrap();
        symlink("target", &candidate).unwrap();
        fs::write(&entry, "safe").unwrap();

        let writer_entry = entry.clone();
        let writer_candidate = candidate.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..10_000 {
                let _ = fs::remove_file(&writer_entry);
                let _ = fs::rename(&writer_candidate, &writer_entry);
                let _ = symlink("target", &writer_candidate);
            }
        });
        std::thread::sleep(Duration::from_millis(10));
        for _ in 0..10_000 {
            if let Ok(bytes) = read_bytes(&entry) {
                assert!(
                    bytes == b"safe" || bytes == b"target",
                    "read followed a concurrently swapped symlink"
                );
            }
        }
        writer.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn read_bytes_rejects_a_fifo_without_blocking() {
        use std::os::unix::fs::FileTypeExt;

        let root = tmpdir("fifo");
        let fifo = root.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        assert!(read_bytes(&fifo).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_scan_reports_every_text_file() {
        let d = tmpdir("scan");
        std::fs::write(d.join("a.txt"), "one\n").unwrap();
        std::fs::write(d.join("b.txt"), "two\n").unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(r.files.len(), 2);
        // By name, not by index. The scan sorts now, but a test that looks up what it wrote is
        // checking the scan rather than the filesystem's ordering, and its failure message says which
        // file is wrong.
        let a = r
            .files
            .iter()
            .find(|f| f.rel == "a.txt")
            .expect("a.txt is missing");
        let b = r
            .files
            .iter()
            .find(|f| f.rel == "b.txt")
            .expect("b.txt is missing");
        assert_eq!(a.hash, hash_content("one\n"));
        assert_eq!(b.hash, hash_content("two\n"));
        // And the order itself is part of the contract now.
        assert_eq!(
            r.files.iter().map(|f| f.rel.as_str()).collect::<Vec<_>>(),
            vec!["a.txt", "b.txt"],
            "the scan must return paths in sorted order"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A binary file is tracked now, with its bytes stored raw and no text content in the
    /// scan result. It used to be skipped entirely, which meant a repository holding an image
    /// could not take a snapshot at all.
    #[test]
    fn a_binary_file_is_tracked_with_its_bytes_and_no_text_content() {
        let d = tmpdir("bin");
        std::fs::write(d.join("a.txt"), "text\n").unwrap();
        std::fs::write(d.join("b.bin"), [0u8, 1, 2, 3]).unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();

        assert_eq!(r.files.len(), 2, "the binary should be in the scan");
        let bin = r
            .files
            .iter()
            .find(|f| f.rel == "b.bin")
            .expect("b.bin is missing from the scan");
        assert!(bin.content.is_empty(), "a binary must not arrive as text");
        assert_eq!(bin.hash, crate::store::hash_bytes(&[0u8, 1, 2, 3]));

        // The binary hash is tracked, but its bytes are NOT in the store yet.
        // A scan is a read path; the object is written when needed (e.g., changeset create).
        // get_object_bytes would fail here; the object is written by changeset create.
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn remember_then_scan_uses_the_cache_for_an_unchanged_file() {
        let d = tmpdir("hit");
        std::fs::write(d.join("a.txt"), "stable\n").unwrap();
        // Backdate the file past the racy window. A freshly written file is
        // deliberately re-read even when its stat matches, because a second
        // write inside the same timestamp would be invisible otherwise.
        backdate(&d.join("a.txt"), 60);
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);

        remember(&conn, &d, "a.txt", &hash_content("stable\n")).unwrap();
        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(r.cached, 1, "an unchanged stat should be a cache hit");
        assert_eq!(r.rehashed, 0);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_edited_seconds_ago_is_reread_even_when_its_stat_matches() {
        // The racy case: same path, same size, written twice close together. The
        // cache must not answer from the first write.
        let d = tmpdir("racy");
        std::fs::write(d.join("a.txt"), "AAAA\n").unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        remember(&conn, &d, "a.txt", &hash_content("WRONG\n")).unwrap();

        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(
            r.files[0].hash,
            hash_content("AAAA\n"),
            "a young file must be reread, not trusted from the cache"
        );
        assert_eq!(r.cached, 0);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_changed_file_is_rehashed_and_the_new_content_returned() {
        let d = tmpdir("miss");
        std::fs::write(d.join("a.txt"), "before\n").unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        remember(&conn, &d, "a.txt", &hash_content("before\n")).unwrap();

        // Sleep past the one-second mtime granularity the cache uses.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(d.join("a.txt"), "after and longer\n").unwrap();

        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(r.files.len(), 1);
        assert_eq!(r.files[0].content, "after and longer\n");
        assert_eq!(r.files[0].hash, hash_content("after and longer\n"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_stale_cache_entry_never_hides_a_content_change() {
        // The stat can match while the bytes differ (same size, same second).
        // The scan rehashes whatever it reads, so the reported hash must follow
        // the content, not the cache row.
        let d = tmpdir("stale");
        std::fs::write(d.join("a.txt"), "AAAA\n").unwrap();
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        remember(&conn, &d, "a.txt", &hash_content("WRONG\n")).unwrap();

        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(
            r.files[0].hash,
            hash_content("AAAA\n"),
            "must hash real content"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cache_hit_does_not_read_the_file() {
        // The point of the cache is not opening the file. An earlier version
        // counted cache hits while still reading and hashing every file, which
        // reported a healthy cache and saved nothing.
        //
        // Proof: put different bytes on disk while keeping the stat identical. A
        // scan that reads would report the new hash. A scan that trusts the cache
        // reports the recorded one.
        let d = tmpdir("noread");
        let p = d.join("a.txt");
        std::fs::write(&p, "aaaa\n").unwrap();
        backdate(&p, 60);
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let recorded = hash_content("aaaa\n");
        remember(&conn, &d, "a.txt", &recorded).unwrap();

        let old = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::fs::write(&p, "bbbb\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(r.cached, 1, "the cache row should answer");
        assert_eq!(r.rehashed, 0, "nothing should have been read");
        assert_eq!(
            r.files[0].hash, recorded,
            "the file must not have been read"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_changed_mtime_forces_a_reread() {
        let d = tmpdir("mtime");
        let p = d.join("a.txt");
        std::fs::write(&p, "one\n").unwrap();
        backdate(&p, 60);
        let conn = mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        remember(&conn, &d, "a.txt", &hash_content("one\n")).unwrap();

        std::fs::write(&p, "a much longer second body\n").unwrap();
        let r = scan_with_cache(
            &conn,
            &d,
            &rules,
            &crate::support::attributes::Rules::default(),
        )
        .unwrap();
        assert_eq!(r.rehashed, 1);
        assert_eq!(r.files[0].hash, hash_content("a much longer second body\n"));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cache_row_from_another_rule_is_not_trusted() {
        // Measured, and it is why the column exists: with a warm cache and the row's hash
        // overwritten while the file on disk stayed the same, `status` reported "modified" and said
        // `1 from the stat cache, 0 re-hashed`. Nothing in the row recorded which rule produced the
        // hash, so nothing could tell a warm cache from one written by a rule that no longer applies.
        //
        // The fixture is that exact shape: a row whose hash does not describe the file, stamped with
        // the current version (must be trusted, and therefore misreport) and then an older one (must
        // be ignored, and therefore read the file).
        let conn = crate::store::tests::mem_db();
        crate::store::migrate(&conn).unwrap();
        let root = crate::support::scratch::scratch("cache-version").unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();

        let rules = crate::store::walk::IgnoreRules::with_defaults(&[]);
        let attrs = crate::support::attributes::Rules::load(&root);
        // First scan populates the cache and settles the row.
        let first = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(first.rehashed, 1, "the first scan has to read the file");

        // The file has to be old enough to trust. A file written moments ago is re-read whatever the
        // cache says - the racy window, 2 s - so without this the test never reaches the code path it
        // is about: it passed with the version filter removed, which is how this was noticed.
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let past_ns = past
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        std::fs::File::options()
            .write(true)
            .open(root.join("a.txt"))
            .unwrap()
            .set_modified(past)
            .unwrap();
        conn.execute(
            "UPDATE worktree_cache SET mtime = ?1 WHERE path = 'a.txt'",
            rusqlite::params![past_ns],
        )
        .unwrap();
        let warm = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(
            warm.cached, 1,
            "the fixture has to reach the trusted-cache path, or the version filter is untested"
        );

        let stamp: i64 = conn
            .query_row(
                "SELECT cache_version FROM worktree_cache WHERE path = 'a.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stamp, CACHE_VERSION,
            "a write has to stamp the current rule"
        );

        // Pretend the rule changed: same version column, different value in it.
        conn.execute(
            "UPDATE worktree_cache SET cache_version = cache_version + 1 WHERE path = 'a.txt'",
            [],
        )
        .unwrap();
        let after = scan_with_cache(&conn, &root, &rules, &attrs).unwrap();
        assert_eq!(
            after.cached, 0,
            "a row stamped by another rule must not be served from the cache"
        );
        assert_eq!(
            after.rehashed, 1,
            "and the file has to be read, which is what makes the stale row harmless"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_cache_answers_only_when_the_stat_has_not_moved() {
        // The pending-changeset check now trusts this answer instead of reading every file, so the
        // four reasons to refuse have to be reasons. A cache that answered "yes" to any of them
        // would report an edited file as unchanged, which is the one thing `status` cannot do.
        let d = std::env::temp_dir().join(format!("gesta-cachehit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let abs = d.join("a.txt");
        std::fs::write(&abs, "hello").unwrap();
        // Age the file past the racy window, the way a real file is after any edit settles.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        let f = std::fs::OpenOptions::new().write(true).open(&abs).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        drop(f);
        let meta = std::fs::metadata(&abs).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        let size = meta.len() as i64;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;

        let mut known = HashMap::new();
        known.insert("a.txt".to_string(), (mtime, size, "hash-1".to_string()));
        assert_eq!(
            cached_hash_if_unchanged(&known, &abs, "a.txt", now).as_deref(),
            Some("hash-1"),
            "an unchanged stat must answer without opening the file"
        );

        // A different size is a different file.
        let mut wrong_size = HashMap::new();
        wrong_size.insert("a.txt".to_string(), (mtime, size + 1, "hash-1".to_string()));
        assert_eq!(
            cached_hash_if_unchanged(&wrong_size, &abs, "a.txt", now),
            None
        );

        // A different modification time is a different file, even at the same size.
        let mut wrong_mtime = HashMap::new();
        wrong_mtime.insert("a.txt".to_string(), (mtime - 1, size, "hash-1".to_string()));
        assert_eq!(
            cached_hash_if_unchanged(&wrong_mtime, &abs, "a.txt", now),
            None
        );

        // A path nobody has cached is not answered at all.
        assert_eq!(cached_hash_if_unchanged(&known, &abs, "b.txt", now), None);

        // A file young enough for two writes to share one timestamp is refused.
        let young_now = mtime + 1;
        assert_eq!(
            cached_hash_if_unchanged(&known, &abs, "a.txt", young_now),
            None,
            "a file inside the racy window must be read, not trusted"
        );

        // A symlink is refused: its own stat does not move when its target changes.
        #[cfg(unix)]
        {
            let link = d.join("link");
            std::os::unix::fs::symlink(&abs, &link).unwrap();
            let lm = std::fs::symlink_metadata(&link).unwrap();
            let lmtime = lm
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as i64;
            let mut link_cache = HashMap::new();
            link_cache.insert(
                "link".to_string(),
                (lmtime, lm.len() as i64, "hash-2".to_string()),
            );
            assert_eq!(
                cached_hash_if_unchanged(&link_cache, &link, "link", now),
                None
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_scan_result_is_sorted_by_path() {
        // `prune_cache` walks this list beside the cached paths with one cursor, and any caller that
        // prints it relies on the order being the same on two machines. The sort is unstable, which
        // is only safe because no two entries share a path - this pins the order the sort exists for.
        let d = std::env::temp_dir().join(format!("gesta-scanorder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for sub in ["b", "a"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
            for n in ["z.txt", "m.txt"] {
                std::fs::write(d.join(sub).join(n), "x\n").unwrap();
            }
        }
        let conn = crate::store::tests::mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let attrs = crate::support::attributes::Rules::load(&d);
        let scanned = scan_with_cache(&conn, &d, &rules, &attrs).unwrap();
        let paths: Vec<&str> = scanned.files.iter().map(|f| f.rel.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted, "the scan must hand back paths in order");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_deleted_file_leaves_the_cache() {
        // The guard that skips `prune_cache` when every cached row was hit rests on the two sets
        // being equal. When one is not, the row must go: a stale row for a deleted path is a row
        // that would answer for a file that comes back with the same size and timestamp.
        let d = std::env::temp_dir().join(format!("gesta-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for n in ["one.txt", "two.txt"] {
            std::fs::write(d.join(n), "x\n").unwrap();
        }
        let conn = crate::store::tests::mem_db();
        let rules = IgnoreRules::with_defaults(&[]);
        let attrs = crate::support::attributes::Rules::load(&d);
        let first = scan_with_cache(&conn, &d, &rules, &attrs).unwrap();
        assert_eq!(first.files.len(), 2);
        assert_eq!(load_cache(&conn).unwrap().len(), 2);

        std::fs::remove_file(d.join("two.txt")).unwrap();
        let second = scan_with_cache(&conn, &d, &rules, &attrs).unwrap();
        assert_eq!(second.files.len(), 1);
        let cached = load_cache(&conn).unwrap();
        assert_eq!(
            cached.len(),
            1,
            "the row for the deleted path must be pruned"
        );
        assert!(cached.contains_key("one.txt"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
