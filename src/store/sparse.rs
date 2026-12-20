//! Sparse checkout: work on part of a repository.
//!
//! A monorepo can be tens of gigabytes, and an agent that needs one module
//! should not pay for the rest. Sparse checkout records a set of path patterns
//! and confines the working tree to them.
//!
//! The dangerous part is not materialising fewer files, it is what a scan does
//! afterwards. A file that is in the branch tree but was never written to disk
//! looks exactly like a file somebody deleted. Getting that wrong turns every
//! `status` into a repository-wide deletion, and the next commit removes
//! everything outside the sparse scope. So the scope is applied to both sides of
//! the comparison: the scan ignores disk paths outside it, and the deleted
//! computation ignores committed paths outside it.

use rusqlite::Connection;
use std::path::Path;

use crate::store::{get_state, set_state};
use crate::{bad, ZResult};

/// Patterns that define the working set. Empty means "everything", which is the
/// default and behaves exactly as before sparse support existed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SparseScope {
    pub patterns: Vec<String>,
}

impl SparseScope {
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Read the scope from repository state.
    pub fn load(conn: &Connection) -> ZResult<SparseScope> {
        let raw = get_state(conn, "sparse_patterns")?.unwrap_or_default();
        Self::parse(&raw)
    }

    /// Parse existing comma-separated sparse state. Commas cannot occur in a repository path.
    pub fn parse(raw: &str) -> ZResult<SparseScope> {
        let mut patterns = Vec::new();
        for part in raw.split(',') {
            let pattern = part.trim();
            if pattern.is_empty() {
                continue;
            }
            // A token scope reads `!pattern` as a deny rule. A sparse pattern does not, and never
            // has: the `!` stayed in the string, matched no path, and the scope silently admitted
            // nothing. Measured: `sparse set '!src'` reported `working tree clean (0 files tracked)`
            // over two tracked files. Refused rather than silently wrong, because a person who
            // typed it meant an exclusion and would have got an empty repository.
            if pattern.starts_with('!') {
                return Err(bad(format!(
                    "invalid sparse pattern {:?}: a sparse scope lists the paths to keep; it has \
                     no '!' exclusion rule, so name the paths you want instead",
                    pattern
                )));
            }
            if pattern.starts_with('/')
                || pattern.contains('\\')
                || pattern.split('/').any(|component| component == "..")
            {
                return Err(bad(format!("invalid sparse pattern {:?}: use repository-relative paths without '..' or backslash", pattern)));
            }
            patterns.push(pattern.to_string());
        }
        Ok(SparseScope { patterns })
    }

    pub fn validate(&self) -> ZResult<()> {
        Self::parse(&self.patterns.join(",")).map(|_| ())
    }

    pub fn save(&self, conn: &Connection) -> ZResult<()> {
        self.validate()?;
        set_state(conn, "sparse_patterns", &self.patterns.join(","))
    }

    pub fn clear(conn: &Connection) -> ZResult<()> {
        set_state(conn, "sparse_patterns", "")
    }

    /// Is this repository-relative path part of the working set?
    ///
    /// A directory prefix matches everything under it, so `crates/api` covers
    /// `crates/api/src/main.rs`. A pattern with no slash matches a file name at
    /// any depth, which is what a person writing `*.md` means.
    pub fn contains(&self, path: &str) -> bool {
        if self.patterns.is_empty() {
            return true;
        }
        self.patterns.iter().any(|pat| {
            // `.` and `./` name the repository root, which is every path. They parse as valid -
            // `trim_start_matches("./")` leaves an empty string - but the literal branch below
            // only treats an empty *after trimming a trailing slash* as "everything", so `.`
            // matched nothing: `sparse set .` then reported `working tree clean (0 files tracked)`
            // over a repository with files in it, and every commit answered "nothing to snapshot".
            // `"."` is not stripped by `trim_start_matches("./")` - that pattern needs two bytes -
            // so it lands here as a literal `.` and matched no path, and `sparse set .` silenced the
            // whole repository. Both spellings of the root mean every path.
            let trimmed = pat.trim_start_matches("./").trim_end_matches('/');
            if trimmed.is_empty() || trimmed == "." {
                return true;
            }
            // Hot path: a pattern with no wildcard is an exact path, a directory prefix, or a bare
            // file name. Checking those directly avoids the glob engine's per-pair allocations and
            // memo table, which is what makes a large scope O(paths * patterns) in practice.
            if !trimmed.contains(['*', '?']) {
                if trimmed.is_empty() {
                    return true;
                }
                if path == trimmed {
                    return true;
                }
                if path.starts_with(trimmed) && path.as_bytes().get(trimmed.len()) == Some(&b'/') {
                    return true;
                }
                return !trimmed.contains('/') && path.rsplit('/').next() == Some(trimmed);
            }
            matches_pattern(pat, path)
        })
    }

    /// Whether a directory could contain any path admitted by this scope.
    ///
    /// `contains` answers one exact path. The walker needs the broader question so it can prune
    /// whole subtrees. Plain prefixes and a literal `dir/**` cone can be matched directly; any
    /// other glob or bare file-name pattern stays conservative because it may match below it.
    pub fn may_match_subtree(&self, dir: &str) -> bool {
        if self.patterns.is_empty() {
            return true;
        }
        self.patterns.iter().any(|raw| {
            let mut pattern = raw.trim_start_matches("./").trim_end_matches('/');
            if pattern.is_empty() || pattern.starts_with('!') {
                return true;
            }
            if let Some(prefix) = pattern.strip_suffix("/**") {
                if prefix.contains(['*', '?', '[', ']']) {
                    return true;
                }
                pattern = prefix;
            } else if pattern.contains(['*', '?']) {
                return true;
            }
            if !pattern.contains('/') {
                return true;
            }
            self.contains(dir)
                || pattern == dir
                || pattern.starts_with(&format!("{dir}/"))
                || dir.starts_with(&format!("{pattern}/"))
        })
    }

    /// Materialise this scope for `branch`. Wrapper so callers do not have to
    /// reach into the module function.
    /// Materialise this scope for `branch`. With `prune`, files the branch tracks outside the
    /// scope are also deleted from disk, which is what makes the working tree actually smaller.
    pub fn checkout_sparse(
        &self,
        conn: &Connection,
        root: &Path,
        branch: &str,
        prune: bool,
    ) -> ZResult<(usize, usize)> {
        checkout_sparse(conn, root, branch, self, prune)
    }

    /// Files in `tree` that fall inside the scope.
    #[cfg(test)]
    pub fn filter<'a, I>(&self, tree: I) -> Vec<String>
    where
        I: IntoIterator<Item = &'a String>,
    {
        if self.patterns.is_empty() {
            return tree.into_iter().cloned().collect();
        }
        tree.into_iter()
            .filter(|p| self.contains(p))
            .cloned()
            .collect()
    }
}

fn matches_pattern(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim_start_matches("./").trim_end_matches('/');
    if pat.is_empty() || pat == "*" || pat == "**" {
        return true;
    }
    if crate::transport::auth::glob_is_match(pat, path) {
        return true;
    }
    // A bare name pattern applies at any depth: `*.md` covers `docs/guide.md`,
    // which is what a person writing it means. Same rule as token scope.
    if !pat.contains('/') {
        let name = path.rsplit('/').next().unwrap_or(path);
        if crate::transport::auth::glob_is_match(pat, name) {
            return true;
        }
    }
    // A directory prefix selects its whole subtree, which is how sparse
    // checkout is described in every tool that has it.
    path.starts_with(&format!("{}/", pat))
}

/// Materialise only the in-scope files of `branch`, and remove in-scope files
/// that the branch no longer has.
///
/// Files outside the scope are left alone on disk: they may be the product of a
/// wider checkout the user made earlier, and deleting them because a narrow
/// checkout happened would destroy work.
pub fn checkout_sparse(
    conn: &Connection,
    root: &Path,
    branch: &str,
    scope: &SparseScope,
    prune: bool,
) -> ZResult<(usize, usize)> {
    let head = match crate::store::branch_head(conn, branch)? {
        Some(h) => h,
        None => return Err(bad(format!("branch {} has no changesets", branch))),
    };
    let tree = crate::store::tree_at(conn, &head)?;

    // Build the set of in-scope paths from the target tree.
    let in_scope_from_tree: std::collections::HashSet<String> = tree
        .iter()
        .filter(|(path, _)| scope.contains(path))
        .map(|(path, _)| path.clone())
        .collect();

    let mut written = 0usize;
    // Out-of-scope tracked paths: still on the branch, deliberately not on disk. Counted up front
    // because the caller reports this number whether or not `prune` deletes their files.
    let kept = tree
        .iter()
        .filter(|(path, _)| !scope.contains(path))
        .count();
    for (path, hash) in &tree {
        if !scope.contains(path) {
            continue;
        }
        if !crate::support::paths::is_repo_relative(path) {
            return Err(crate::bad(format!(
                "the tree holds an entry that is not a path inside the repository: {:?}",
                path
            )));
        }
        let content = crate::store::get_object_bytes(conn, hash)?;
        let target = root.join(path);
        if !target.starts_with(root) {
            return Err(crate::bad(format!(
                "the tree entry {} resolves outside the repository",
                path
            )));
        }
        // The `starts_with` above is lexical and says nothing about symlinks on the way; `write_safe`
        // refuses a symlinked component and does the `create_dir_all` itself (#433).
        crate::support::safe_write::write_safe(root, path, &content)?;
        written += 1;
    }

    // Remove in-scope files that are on disk but no longer in the target tree.
    // Also remove empty in-scope directories.
    remove_stale_in_scope(root, scope, &in_scope_from_tree)?;
    if prune {
        remove_out_of_scope(conn, root, branch, scope, &in_scope_from_tree)?;
    }

    Ok((written, kept))
}

/// Whether a repository-relative path is the tool's own bookkeeping rather than content.
///
/// A scope is matched against paths, and a scope that matches everything (`.`, `*`, `**`) matches
/// `.gesta/gesta.db` and `.git/objects/...` too. The prune walk then treats every one of them as an
/// in-scope file that left the tree and deletes it: `gesta sparse set '**'` removed the store the
/// scope is recorded in, and the repository was gone.
fn is_internal(rel: &str) -> bool {
    let first = rel.split('/').next().unwrap_or(rel);
    first == ".gesta" || first == ".git"
}

/// Remove in-scope files that are on disk but no longer in the target tree.
/// Also prune empty in-scope directories.
fn remove_stale_in_scope(
    root: &Path,
    scope: &SparseScope,
    in_scope_from_tree: &std::collections::HashSet<String>,
) -> ZResult<()> {
    let mut stale_files = Vec::new();

    // Walk the repository root and collect in-scope files on disk.
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let rel = match path.strip_prefix(root) {
                Ok(p) => p.to_string_lossy().to_string(),
                Err(_) => continue,
            };
            // The scope does not admit it, or it is the store and the git directory: never descend
            // into either, and never treat anything inside them as stale content.
            if !scope.contains(&rel) || is_internal(&rel) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            if !in_scope_from_tree.contains(&rel) {
                stale_files.push(path);
            }
        }
    }

    for file in &stale_files {
        let _ = std::fs::remove_file(file);
    }

    // Prune empty in-scope directories. Walk bottom-up so we can remove
    // directories after their children are gone.
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let mut is_empty = true;
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let rel = match path.strip_prefix(root) {
                Ok(p) => p.to_string_lossy().to_string(),
                Err(_) => continue,
            };
            // `.gesta` is where the store lives: an empty-looking bookkeeping directory must not
            // be pruned, or the next command cannot open the repository.
            if !scope.contains(&rel) || is_internal(&rel) {
                continue;
            }
            is_empty = false;
            if meta.is_dir() {
                stack.push(path);
            }
        }
        if is_empty && dir != root {
            dirs.push(dir);
        }
    }

    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in &dirs {
        let _ = std::fs::remove_dir(dir);
    }

    Ok(())
}

/// Delete the files the branch tracks outside `scope`, and remove the directories they leave empty.
///
/// Only tracked paths are removed. An untracked file outside the scope is the user's own work, and
/// a narrow checkout has no business deleting it - which is why this runs only when asked.
///
/// Without it, `sparse set` narrowed what the tool *considered* without narrowing anything on disk:
/// a 2 module scope of a 100,000 file monorepo left 100,000 files and 393 MB in place, against
/// 4,000 files and 16 MB with it.
fn remove_out_of_scope(
    conn: &Connection,
    root: &Path,
    branch: &str,
    scope: &SparseScope,
    in_scope_from_tree: &std::collections::HashSet<String>,
) -> ZResult<usize> {
    let head = match crate::store::branch_head(conn, branch)? {
        Some(h) => h,
        None => return Ok(0),
    };
    let tree = crate::store::tree_at(conn, &head)?;
    let mut removed = 0usize;
    let mut dirs: std::collections::BTreeSet<std::path::PathBuf> =
        std::collections::BTreeSet::new();
    // An edit outside the scope is content the branch does not have. Deleting it to make the tree
    // smaller throws away work nobody asked to lose, and the command's own summary ("still on the
    // branch") is then false for exactly those paths. Measured by hand: an edited `a.txt`, then
    // `sparse set src --prune`, and the edit was gone with no way back - the branch holds the
    // committed bytes, not the ones that were on disk.
    let mut edited: Vec<String> = Vec::new();
    for (path, hash) in &tree {
        if scope.contains(path) || in_scope_from_tree.contains(path) {
            continue;
        }
        if !crate::support::paths::is_repo_relative(path) {
            continue;
        }
        let target = root.join(path);
        if !target.starts_with(root) {
            continue;
        }
        if let Ok(disk) = crate::store::hash_file(&target) {
            if &disk != hash {
                edited.push(path.clone());
                continue;
            }
        }
        // Already gone, or not a regular file: nothing to delete either way.
        if std::fs::remove_file(&target).is_ok() {
            removed += 1;
            if let Some(parent) = target.parent() {
                dirs.insert(parent.to_path_buf());
            }
        }
    }
    if !edited.is_empty() {
        edited.sort();
        let shown: Vec<&str> = edited.iter().take(3).map(String::as_str).collect();
        return Err(crate::bad(format!(
            "--prune would delete {} file(s) outside the scope that have changes the branch does \
             not have: {}{}. Commit them or drop them first; `sparse set` without `--prune` leaves \
             them on disk.",
            edited.len(),
            shown.join(", "),
            if edited.len() > shown.len() {
                ", ..."
            } else {
                ""
            }
        )));
    }
    // Deepest first, so a directory that only becomes empty once its children go is removed too.
    let mut dirs: Vec<_> = dirs.into_iter().collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs {
        let _ = std::fs::remove_dir(&dir);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_negated_sparse_pattern_is_refused_rather_than_silently_matching_nothing() {
        // A token scope reads `!pattern` as a deny rule. A sparse scope never did: the `!` stayed in
        // the string, matched no path, and the scope silently admitted nothing. Measured by hand:
        // `sparse set '!src'` reported `working tree clean (0 files tracked)` over two tracked
        // files - a person asking to exclude one directory and getting an empty repository.
        for raw in ["!src", "!docs/**", "!,src"] {
            let err = match SparseScope::parse(raw) {
                Ok(s) => panic!("{raw:?} was accepted as {:?}", s.patterns),
                Err(e) => e.to_string(),
            };
            assert!(
                err.contains("no '!' exclusion rule"),
                "the refusal must say why: {err}"
            );
        }
        // A deny rule mixed with an allow is refused too: the allow would be honoured and the deny
        // silently dropped, which is the same wrong answer in a quieter shape.
        assert!(SparseScope::parse("src,!api").is_err());
        assert_eq!(
            SparseScope::parse("src,api").unwrap().patterns,
            vec!["src", "api"]
        );
    }

    #[test]
    fn sparse_patterns_reject_paths_that_escape_the_repository() {
        for invalid in ["../secret", "/etc/passwd", "docs/../secret", "src\\file"] {
            assert!(SparseScope::parse(invalid).is_err(), "accepted {invalid:?}");
        }
        assert_eq!(
            SparseScope::parse("src/**,docs").unwrap().patterns,
            vec!["src/**", "docs"]
        );
    }

    #[test]
    fn a_tree_entry_that_is_not_a_repo_path_is_refused_before_the_join() {
        // #98: `root.join(path)` with an entry read out of the tree. A tree can hold what a push or a
        // bundle restore put there, so the path is not necessarily one this binary wrote. This runs
        // the real `checkout_sparse` against a tree whose entry climbs, so the guard is what fails if
        // it is removed, not a restatement of the rule.
        use crate::store::tests::mem_db;

        let conn = mem_db();
        let hash = crate::store::put_object_bytes(&conn, b"owned\n").unwrap();
        // The row a corrupted or hostile history would carry.
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch)
             VALUES('cs1', 'x', 'a', 0, 'committed', NULL, NULL, 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs1', '../../escaped.txt', NULL, ?1)",
            rusqlite::params![hash],
        )
        .unwrap();
        // `mem_db` already creates `main`, so the head is moved rather than inserted.
        conn.execute("UPDATE branches SET head = 'cs1' WHERE name = 'main'", [])
            .unwrap();

        let dir = std::env::temp_dir().join(format!("gesta-sparse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The file the escape would create, one level above the repository root.
        let escaped = dir
            .parent()
            .expect("temp dir has a parent")
            .join("escaped.txt");
        let _ = std::fs::remove_file(&escaped);

        let scope = SparseScope::default();
        let err = match scope.checkout_sparse(&conn, &dir, "main", false) {
            Ok(_) => panic!("a climbing tree entry was checked out"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("not a path inside the repository") && err.contains("escaped.txt"),
            "the refusal must name the entry: {err}"
        );
        assert!(!escaped.exists(), "nothing may be written outside the root");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scope_that_matches_everything_keeps_the_store_and_the_git_directory() {
        // `sparse set '**'` matches `.gesta/gesta.db` and `.git/HEAD` because a scope is matched
        // against paths. The stale-file walk then counted both as in-scope files that had left the
        // tree and deleted them, so the repository lost the store that records the scope.
        use crate::store::tests::mem_db;

        let conn = mem_db();
        let hash = crate::store::put_object_bytes(&conn, b"content\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch)
             VALUES('cs1', 'x', 'a', 0, 'committed', NULL, NULL, 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs1', 'a.txt', NULL, ?1)",
            rusqlite::params![hash],
        )
        .unwrap();
        conn.execute("UPDATE branches SET head = 'cs1' WHERE name = 'main'", [])
            .unwrap();

        let dir =
            std::env::temp_dir().join(format!("gesta-sparse-internal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
        std::fs::write(dir.join(".gesta/gesta.db"), b"store").unwrap();
        std::fs::write(dir.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();

        let scope = SparseScope {
            patterns: vec!["**".to_string()],
        };
        scope
            .checkout_sparse(&conn, &dir, "main", false)
            .expect("a broad scope is a legal request");
        assert!(
            dir.join(".gesta/gesta.db").exists(),
            "the store the scope is recorded in was deleted by the scope"
        );
        assert!(
            dir.join(".git/HEAD").exists(),
            "the git directory was deleted by the scope"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_refuses_to_delete_an_edit_the_branch_does_not_have() {
        // `sparse set --prune` deletes tracked files outside the scope, and it decided that by
        // looking at the branch alone. A file edited on disk was deleted along with the clean ones,
        // and the summary said the content was "still on the branch", which was false for that file.
        use crate::store::tests::mem_db;

        let conn = mem_db();
        let hash = crate::store::put_object_bytes(&conn, b"committed\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch)
             VALUES('cs1', 'x', 'a', 0, 'committed', NULL, NULL, 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs1', 'a.txt', NULL, ?1)",
            rusqlite::params![hash],
        )
        .unwrap();
        conn.execute("UPDATE branches SET head = 'cs1' WHERE name = 'main'", [])
            .unwrap();

        let dir = std::env::temp_dir().join(format!("gesta-sparse-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"edited on disk\n").unwrap();

        let scope = SparseScope {
            patterns: vec!["src/**".to_string()],
        };
        let err = match scope.checkout_sparse(&conn, &dir, "main", true) {
            Ok(_) => panic!("prune deleted an edit the branch does not have"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("a.txt"),
            "the refusal must name the file: {err}"
        );
        assert_eq!(
            std::fs::read(dir.join("a.txt")).unwrap(),
            b"edited on disk\n",
            "the edit must still be on disk"
        );

        // A file that matches the branch is still pruned: the guard is about lost work, not about
        // refusing to narrow the tree at all.
        std::fs::write(dir.join("a.txt"), b"committed\n").unwrap();
        let (_, kept) = scope
            .checkout_sparse(&conn, &dir, "main", true)
            .expect("a clean out-of-scope file is pruned");
        assert_eq!(kept, 1);
        assert!(!dir.join("a.txt").exists(), "the clean file should be gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_repository_root_written_as_a_dot_contains_everything() {
        // `.` and `./` parse as valid patterns - `trim_start_matches("./")` leaves an empty string -
        // but the literal branch only read an empty string *after trimming a trailing slash* as
        // "everything". So `.` matched nothing: `sparse set .` reported `working tree clean
        // (0 files tracked)` over a repository with files in it, and every commit answered
        // "nothing to snapshot".
        for raw in [".", "./"] {
            let s = SparseScope::parse(raw).expect("the root is a valid scope");
            assert!(s.contains("a.txt"), "{raw:?} did not contain a root file");
            assert!(
                s.contains("src/deep/nested.rs"),
                "{raw:?} did not contain a nested file"
            );
            assert!(s.may_match_subtree("src"), "{raw:?} pruned a subtree");
        }
    }

    #[test]
    fn an_empty_scope_contains_everything() {
        let s = SparseScope::default();
        assert!(s.contains("src/main.rs"));
        assert!(s.contains("anything/at/all.txt"));
    }

    #[test]
    fn a_directory_pattern_covers_its_subtree() {
        let s = SparseScope {
            patterns: vec!["crates/api".into()],
        };
        assert!(s.contains("crates/api"));
        assert!(s.contains("crates/api/src/main.rs"));
        assert!(!s.contains("crates/web/src/main.rs"));
        // A sibling whose name merely starts the same must not match.
        assert!(!s.contains("crates/api2/src/main.rs"));
    }

    #[test]
    fn a_glob_pattern_matches_across_depths() {
        let s = SparseScope {
            patterns: vec!["docs/**".into()],
        };
        assert!(s.contains("docs/a.md"));
        assert!(s.contains("docs/deep/nested/b.md"));
        assert!(!s.contains("src/a.rs"));
    }

    #[test]
    fn a_bare_name_pattern_matches_at_any_depth() {
        let s = SparseScope {
            patterns: vec!["*.md".into()],
        };
        assert!(s.contains("README.md"));
        assert!(s.contains("docs/guide.md"));
        assert!(!s.contains("src/main.rs"));
    }

    #[test]
    fn filtering_a_tree_keeps_only_in_scope_paths() {
        let s = SparseScope {
            patterns: vec!["src/**".into()],
        };
        let tree = [
            "src/a.rs".to_string(),
            "docs/b.md".to_string(),
            "src/c/d.rs".to_string(),
        ];
        let out = s.filter(tree.iter());
        assert_eq!(out, vec!["src/a.rs".to_string(), "src/c/d.rs".to_string()]);
    }

    #[test]
    fn a_scope_survives_a_save_and_load() {
        let conn = crate::store::tests::mem_db();
        assert!(SparseScope::load(&conn).unwrap().is_empty());
        let s = SparseScope {
            patterns: vec!["src/**".into(), "docs".into()],
        };
        s.save(&conn).unwrap();
        assert_eq!(SparseScope::load(&conn).unwrap(), s);
        SparseScope::clear(&conn).unwrap();
        assert!(SparseScope::load(&conn).unwrap().is_empty());
    }

    #[test]
    fn sparse_scope_prunes_only_subtrees_that_cannot_match() {
        let scope = SparseScope {
            patterns: vec!["pkg/api/**".into(), "docs/readme.md".into()],
        };
        assert!(!scope.may_match_subtree("pkg/web"));
        assert!(!scope.may_match_subtree("vendor/other"));
        assert!(scope.may_match_subtree("pkg"));
        assert!(scope.may_match_subtree("pkg/api"));
        assert!(scope.may_match_subtree("pkg/api/src"));
        assert!(scope.may_match_subtree("docs"));
        assert!(scope.may_match_subtree("docs/readme.md"));

        let glob = SparseScope {
            patterns: vec!["pkg/*/src/**".into()],
        };
        assert!(
            glob.may_match_subtree("pkg/any"),
            "non-cone glob must stay conservative"
        );
        let basename = SparseScope {
            patterns: vec!["*.rs".into()],
        };
        assert!(
            basename.may_match_subtree("vendor/lib"),
            "basename glob can match at any depth"
        );
        assert!(SparseScope::default().may_match_subtree("anything"));
    }

    #[test]
    fn a_scope_that_matches_nothing_matches_no_path() {
        let s = SparseScope {
            patterns: vec!["no-such-dir".into(), "missing/**".into()],
        };
        assert!(!s.contains("src/main.rs"));
        assert!(!s.contains("docs/guide.md"));
        assert!(!s.contains("no-such-dir-2/x"));
        // The name itself matches exactly; a sibling sharing the prefix does not.
        assert!(s.contains("no-such-dir"));
        assert!(!s.contains("other/no-such-dir-3"));
    }

    #[test]
    fn an_empty_pattern_matches_everything() {
        // A saved scope of [""] - what old state writes - must not hide the whole repository.
        let s = SparseScope {
            patterns: vec![String::new()],
        };
        assert!(!s.is_empty());
        assert!(s.contains("anything/at/all.txt"));
    }

    #[test]
    fn a_pattern_without_a_wildcard_matches_the_same_as_the_glob_engine() {
        let s = SparseScope {
            patterns: vec!["crates/api".into(), "./docs/".into(), "README.md".into()],
        };
        assert!(s.contains("crates/api"));
        assert!(s.contains("crates/api/src/main.rs"));
        assert!(!s.contains("crates/api2/src/main.rs"));
        assert!(s.contains("docs/guide.md"));
        assert!(!s.contains("docs-old/guide.md"));
        assert!(s.contains("README.md"));
        assert!(s.contains("deep/README.md"));
        assert!(!s.contains("src/main.rs"));
    }

    #[test]
    fn two_patterns_combine_rather_than_replacing() {
        let s = SparseScope {
            patterns: vec!["src/**".into(), "tests/**".into()],
        };
        assert!(s.contains("src/a.rs"));
        assert!(s.contains("tests/b.rs"));
        assert!(!s.contains("docs/c.md"));
    }
}
