//! The tree behind `gesta mount`, with no filesystem driver in it.
//!
//! A mount is two things: a lookup structure over a branch's paths, and a driver that turns
//! lookups into the calls an operating system makes. Only the second half is platform specific.
//! Keeping the first half here means the rules a reader sees (what counts as a directory, what a
//! name may contain, what a read past the end returns) are decided once and tested on every
//! platform, instead of being re-derived inside two drivers that cannot both run on one machine.
//!
//! The structure is read-only on purpose. A writable view has to answer what a write means when the
//! branch is not checked out, which is a merge policy; a filesystem that silently discards a write
//! is worse than one that refuses it.
// The mount drivers use different halves of this module: the Linux one reads files through
// `read_into`, the macOS one drives checkout through `lookup` and `is_dir`, and Windows uses neither
// on this platform's build. So on any one target some item here has no caller, and clippy runs with
// `-D warnings` in the macOS job. That job is where this surfaced, as `enum Node is never used` and
// `methods is_empty, file_count, dir_count, lookup, is_dir are never used`, which a Linux gate cannot
// see. The allow is at module scope because the dead items differ by platform and enumerating them
// per platform is a list that goes stale the next time a driver calls one more method.
#![allow(dead_code)]

use std::collections::HashMap;

/// The most a single path component may be. A directory entry in both the NT and the POSIX formats
/// carries a name bounded by 255. A longer one cannot be represented at all, so it is skipped rather
/// than failing the listing that contains it.
pub const MAX_NAME: usize = 255;

/// One entry in a listing.
///
/// It carries no size. The size is one hashmap lookup away through [`TreeIndex::size_of`], and
/// carrying it here meant every listing read a map no caller used, on the driver that only needs
/// names.
pub struct Entry {
    /// The name, one component, never containing a separator.
    pub name: String,
    pub is_dir: bool,
}

/// What a lookup found.
pub enum Node {
    /// The branch root.
    Root,
    Dir,
    File {
        size: u64,
    },
}

/// A branch's paths, and the directories implied by them.
pub struct TreeIndex {
    /// Repository path to blob hash. The root is not in here.
    files: HashMap<String, String>,
    /// Repository path to recorded size, loaded with the files so a listing never queries per entry.
    sizes: HashMap<String, u64>,
    /// Directory path to its immediate child names, sorted. The root directory is the empty string.
    dirs: HashMap<String, Vec<String>>,
}

impl TreeIndex {
    /// Build an index from path/hash/size triples.
    ///
    /// A file whose size is unknown reports zero rather than dropping out of the listing, because a
    /// file of unknown length is still a file a reader can open and read.
    pub fn new(rows: impl IntoIterator<Item = (String, String, u64)>) -> Self {
        let mut files = HashMap::new();
        let mut sizes = HashMap::new();
        let mut dirs: HashMap<String, Vec<String>> = HashMap::new();
        dirs.entry(String::new()).or_default();

        for (path, hash, size) in rows {
            let parts = normalise_components(&path);
            if parts.is_empty() {
                continue;
            }
            // Every proper prefix of a path is a directory: a/b/c means a and a/b exist whether or
            // not any file sits directly inside them.
            for i in 1..parts.len() {
                let dir = parts[..i].join("/");
                let name = parts[i - 1].clone();
                let parent = if i == 1 {
                    String::new()
                } else {
                    parts[..i - 1].join("/")
                };
                dirs.entry(dir).or_default();
                let children = dirs.entry(parent).or_default();
                if !children.iter().any(|c| c == &name) {
                    children.push(name);
                }
            }
            // And the file's own parent holds its last component.
            let parent = if parts.len() == 1 {
                String::new()
            } else {
                parts[..parts.len() - 1].join("/")
            };
            let name = parts[parts.len() - 1].clone();
            let children = dirs.entry(parent).or_default();
            if !children.iter().any(|c| c == &name) {
                children.push(name);
            }
            sizes.insert(path.clone(), size);
            files.insert(path, hash);
        }

        // Sort once here so both drivers list in the same order without either of them sorting, and
        // so a listing is stable across runs, which a test can rely on.
        for children in dirs.values_mut() {
            children.sort();
        }

        TreeIndex { files, sizes, dirs }
    }

    /// Load a branch's tree from a store.
    ///
    /// One query for the whole tree, joined to `objects` for the sizes: a listing of a thousand files
    /// that asked for each size separately would run a thousand queries to answer one read of one
    /// directory.
    pub fn from_store(root: &std::path::Path, branch: &str) -> crate::ZResult<Self> {
        let conn = crate::store::open_db(root)?;
        let mut stmt = conn.prepare(
            "SELECT t.path, t.hash, COALESCE(o.size, 0)
               FROM branch_tree t
          LEFT JOIN objects o ON o.hash = t.hash
              WHERE t.branch = ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![branch], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2).unwrap_or(0).max(0) as u64,
            ))
        })?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row?);
        }
        Ok(Self::new(collected))
    }

    /// True when the branch has no files, which is what makes a mount not worth making.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    /// Answer what a path is.
    ///
    /// An empty path, `.`, or `/` is the root. A path that names a file answers with its hash and
    /// size even when it is also a directory prefix, because a repository cannot hold both and the
    /// file is the more specific answer.
    pub fn lookup(&self, path: &str) -> Option<Node> {
        let key = clean_path(path);
        if key.is_empty() {
            return Some(Node::Root);
        }
        if self.files.contains_key(&key) {
            return Some(Node::File {
                size: self.sizes.get(&key).copied().unwrap_or(0),
            });
        }
        if self.dirs.contains_key(&key) {
            return Some(Node::Dir);
        }
        None
    }

    /// The immediate children of a directory, sorted, with the facts a listing needs.
    ///
    /// A path that is neither the root nor a directory answers with an empty list rather than an
    /// error: a listing call has no way to report "not a directory" that a reader can act on.
    pub fn children(&self, dir: &str) -> Vec<Entry> {
        let key = clean_path(dir);
        let Some(names) = self.dirs.get(&key) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let full = if key.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", key, name)
            };
            out.push(Entry {
                name: name.clone(),
                is_dir: !self.files.contains_key(&full),
            });
        }
        out
    }

    /// True when the path is a directory the index knows.
    pub fn is_dir(&self, path: &str) -> bool {
        self.dirs.contains_key(&clean_path(path))
    }

    /// A file's recorded size, without reading its body.
    ///
    /// The Windows driver asks this once per directory entry, because its listing format carries a
    /// size and it does not look each entry up. The Linux driver takes the size from `lookup`, so on
    /// Linux this has no caller.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn size_of(&self, path: &str) -> u64 {
        self.sizes.get(&clean_path(path)).copied().unwrap_or(0)
    }

    /// A file's body, from the object store by hash.
    ///
    /// `None` covers both "no such file" and "the bytes are gone", and the drivers report the second
    /// as an I/O error rather than as an empty file: a reader told a missing object is zero bytes
    /// long would treat corruption as a legitimately empty file.
    pub fn hash_of(&self, path: &str) -> Option<String> {
        self.files.get(&clean_path(path)).cloned()
    }

    pub fn body_of(&self, root: &std::path::Path, path: &str) -> Option<Vec<u8>> {
        let hash = self.files.get(&clean_path(path))?.clone();
        let conn = crate::store::open_db(root).ok()?;
        crate::store::get_object_bytes(&conn, &hash).ok()
    }
}

/// Split a path into its components, dropping empty ones and `.`, and refusing to climb with `..`.
///
/// A `..` is dropped rather than resolved, because resolving it could name a path outside the root;
/// dropping it keeps every path inside the branch.
fn normalise_components(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .map(|c| c.to_string())
        .collect()
}

/// The canonical form of a path: components joined by one separator, no leading or trailing one.
fn clean_path(path: &str) -> String {
    normalise_components(path).join("/")
}

/// Copy a file's bytes into `buffer` starting at `offset`, returning how many were written.
///
/// Reading at or past the end is zero bytes and not an error: a reader that tests for end of file by
/// reading one byte past it does this on every file it opens.
///
/// The Linux driver copies into the caller's buffer this way. The Windows one hands its own buffer
/// type to the copy instead, so on Windows this has no caller.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn read_into(body: &[u8], offset: u64, buffer: &mut [u8]) -> usize {
    let start = offset as usize;
    if start >= body.len() {
        return 0;
    }
    let end = (start + buffer.len()).min(body.len());
    let n = end - start;
    buffer[..n].copy_from_slice(&body[start..end]);
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> TreeIndex {
        TreeIndex::new(vec![
            ("src/main.rs".to_string(), "h1".to_string(), 100),
            ("src/store/vfs.rs".to_string(), "h2".to_string(), 200),
            ("README.md".to_string(), "h3".to_string(), 50),
        ])
    }

    #[test]
    fn a_path_implies_every_directory_above_it() {
        let t = sample();
        assert!(t.is_dir(""));
        assert!(t.is_dir("src"));
        assert!(t.is_dir("src/store"));
        assert!(!t.is_dir("src/store/vfs.rs"));
    }

    #[test]
    fn the_root_lists_top_level_names_only() {
        let t = sample();
        let entries = t.children("");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["README.md", "src"]);
        assert!(!entries[0].is_dir);
        assert_eq!(t.size_of("README.md"), 50);
        assert!(entries[1].is_dir);
        assert_eq!(t.size_of("src"), 0);
    }

    #[test]
    fn a_nested_directory_lists_its_own_children() {
        let t = sample();
        let names: Vec<String> = t.children("src").into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["main.rs".to_string(), "store".to_string()]);
    }

    #[test]
    fn a_file_lookup_carries_its_size_so_a_listing_need_not_query_per_entry() {
        let t = sample();
        match t.lookup("src/store/vfs.rs") {
            Some(Node::File { size }) => assert_eq!(size, 200),
            _ => panic!("expected a file"),
        }
    }

    #[test]
    fn a_missing_path_is_none_and_not_an_empty_result_that_looks_like_a_directory() {
        let t = sample();
        assert!(t.lookup("nope").is_none());
        assert!(t.lookup("src/nope.rs").is_none());
    }

    #[test]
    fn trailing_and_doubled_separators_name_the_same_path() {
        let t = sample();
        assert!(matches!(t.lookup("src//main.rs/"), Some(Node::File { .. })));
        assert!(matches!(t.lookup("./src/main.rs"), Some(Node::File { .. })));
    }

    #[test]
    fn climbing_out_of_the_tree_is_dropped_and_cannot_reach_above_the_root() {
        let t = sample();
        // `..` components are dropped, so this resolves to src/main.rs and never escapes.
        assert!(matches!(
            t.lookup("../../src/main.rs"),
            Some(Node::File { .. })
        ));
        assert!(t.lookup("../../../etc/passwd").is_none());
    }

    #[test]
    fn reading_past_the_end_is_zero_bytes_and_not_an_error() {
        let body = b"hello";
        let mut buf = [0u8; 16];
        assert_eq!(read_into(body, 0, &mut buf), 5);
        assert_eq!(&buf[..5], b"hello");
        assert_eq!(read_into(body, 5, &mut buf), 0);
        assert_eq!(read_into(body, 999, &mut buf), 0);
    }

    #[test]
    fn a_read_that_starts_inside_the_body_returns_the_rest_only() {
        let body = b"abcdef";
        let mut buf = [0u8; 3];
        assert_eq!(read_into(body, 2, &mut buf), 3);
        assert_eq!(&buf[..3], b"cde");
        let mut big = [0u8; 100];
        assert_eq!(read_into(body, 2, &mut big), 4);
        assert_eq!(&big[..4], b"cdef");
    }

    #[test]
    fn a_file_whose_size_is_unknown_still_appears_in_the_listing() {
        // The join is a LEFT JOIN, so a missing object row gives zero and not a gap. A file that
        // vanishes from a listing because its size could not be read is a file a reader cannot find
        // even though the branch holds it.
        let t = TreeIndex::new(vec![("a.txt".to_string(), "h".to_string(), 0)]);
        let entries = t.children("");
        assert_eq!(entries.len(), 1);
        assert_eq!(t.size_of("a.txt"), 0);
        assert!(!entries[0].is_dir);
    }

    #[test]
    fn the_index_reports_what_it_holds() {
        let t = sample();
        assert_eq!(t.file_count(), 3);
        assert_eq!(t.dir_count(), 3); // "", "src", "src/store"
        assert!(!t.is_empty());
        assert!(TreeIndex::new(Vec::new()).is_empty());
    }
}
