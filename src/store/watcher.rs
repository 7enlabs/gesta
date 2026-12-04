//! Filesystem watcher for `gesta status`.
//!
//! Keeps an in-memory map of `(path, size, mtime, hash)` and a set of changed paths.
//! On each `status`, only paths in the changed set are re-stat'd and re-hashed;
//! everything else is served from the map.
//!
//! The watcher is a best-effort cache: if events are missed, `status` falls back
//! to a full rescan via `invalidate_all()`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::Connection;

use crate::store::hash_bytes;
use crate::ZResult;

/// One file's stat + content hash.
#[derive(Clone, Debug)]
struct FileState {
    size: i64,
    mtime_ns: i64,
    hash: String,
}

/// Watches a repo root and keeps an in-memory file-state map plus a changed-path set.
pub struct RepoWatcher {
    root: PathBuf,
    state: Arc<RwLock<HashMap<String, FileState>>>,
    /// Paths that changed since the last `status` cleared the set.
    changed: Arc<RwLock<HashSet<String>>>,
    watcher: Option<RecommendedWatcher>,
}

impl RepoWatcher {
    pub fn new(root: &Path) -> ZResult<Self> {
        let state: HashMap<String, FileState> = HashMap::new();
        let changed: HashSet<String> = HashSet::new();
        let state_clone = Arc::new(RwLock::new(state));
        let changed_clone = Arc::new(RwLock::new(changed));
        let state_for_cb = state_clone.clone();
        let changed_for_cb = changed_clone.clone();
        let root_for_cb = root.to_path_buf();

        let watcher = RecommendedWatcher::new(
            move |res: Result<notify::Event, notify::Error>| {
                if let Ok(event) = res {
                    for path in &event.paths {
                        let Ok(rel) = path.strip_prefix(&root_for_cb) else {
                            continue;
                        };
                        let rel_str = rel.to_string_lossy().to_string();
                        let mut guard = changed_for_cb.write().unwrap();
                        guard.insert(rel_str.clone());
                        // Also evict from state map so it gets re-hashed
                        let mut state_guard = state_for_cb.write().unwrap();
                        state_guard.remove(&rel_str);
                    }
                }
            },
            notify::Config::default(),
        )
        .map_err(|e| format!("notify watcher: {e}"))?;

        let mut w = Self {
            root: root.to_path_buf(),
            state: state_clone,
            changed: changed_clone,
            watcher: Some(watcher),
        };

        w.watch()?;
        Ok(w)
    }

    fn watch(&mut self) -> ZResult<()> {
        let watcher = self.watcher.as_mut().unwrap();
        watcher.watch(&self.root, RecursiveMode::Recursive).map_err(|e| {
            format!("notify watch root: {e}")
        })?;
        Ok(())
    }

    /// Get the file hash for `rel`, using the watcher cache or hashing from disk.
    pub fn get_or_hash(&self, _conn: &Connection, rel: &str) -> ZResult<Option<String>> {
        {
            let guard = self.state.read().unwrap();
            if let Some(st) = guard.get(rel) {
                return Ok(Some(st.hash.clone()));
            }
        }

        let abs = self.root.join(rel);
        match std::fs::read(&abs) {
            Ok(bytes) => {
                let hash = hash_bytes(&bytes);
                let meta = match abs.metadata() {
                    Ok(m) => m,
                    Err(_) => return Ok(None),
                };
                let size = meta.len() as i64;
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as i64)
                    .unwrap_or(0);

                let mut guard = self.state.write().unwrap();
                guard.insert(
                    rel.to_string(),
                    FileState {
                        size,
                        mtime_ns,
                        hash: hash.clone(),
                    },
                );
                Ok(Some(hash))
            }
            Err(_) => Ok(None),
        }
    }

    /// Take the set of changed paths and clear it. Call after each `status`.
    pub fn take_changed(&self) -> HashSet<String> {
        self.changed.write().unwrap().drain().collect()
    }

    /// Invalidate all entries (used when the watcher may have missed events).
    pub fn invalidate_all(&self) {
        self.state.write().unwrap().clear();
        self.changed.write().unwrap().clear();
    }

    pub fn len(&self) -> usize {
        self.state.read().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.state.read().unwrap().is_empty()
    }

    /// Dummy watcher when notify fails to initialize. Always empty, always clean.
    pub(crate) fn dummy(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            state: Arc::new(RwLock::new(HashMap::new())),
            changed: Arc::new(RwLock::new(HashSet::new())),
            watcher: None,
        }
    }
}

impl Default for RepoWatcher {
    fn default() -> Self {
        Self::new(Path::new(".")).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_empty_root() {
        let tmp = std::env::temp_dir().join(format!("gesta-watcher-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        let w = RepoWatcher::new(&tmp);
        assert!(w.is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
