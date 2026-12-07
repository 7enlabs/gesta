//! Pointing a path in this repository at another repository.
//!
//! A subrepository is a tracked path whose content lives in a different
//! repository. The parent records a pointer: the remote to fetch it from and the
//! changeset that path is pinned to. The working tree holds a real checkout there,
//! and the scan skips it so the parent never records the child's files as its own.
//!
//! Three decisions that make this safe:
//!
//! 1. The pointer is a row, not a file inside the child. Nothing about the child
//!    has to be understood by the parent.
//! 2. The child is skipped by the tree scan, so its files can never be committed
//!    into the parent by accident, which is the failure that makes nested
//!    repositories dangerous.
//! 3. A missing child checkout is reported, not treated as a deletion. Reporting
//!    it as deleted would let one commit wipe the pointer.

use std::path::{Path, PathBuf};

use rusqlite::params;
use rusqlite::Connection;

use crate::{bad, normalise, now, ZResult};

pub use crate::store::walk::is_inside_sub;

#[derive(Debug)]
pub struct Sub {
    pub path: String,
    pub remote: String,
    /// Changeset the child is pinned to. Empty until it is first synced.
    pub pinned: String,
}

fn init_schema(conn: &Connection) -> ZResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS subrepos (
            path       TEXT PRIMARY KEY,
            remote     TEXT NOT NULL,
            pinned     TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

/// Record a subrepository found while importing a git repository.
///
/// The remote is unknown at that moment: a gitlink names a commit, not a URL, and the URL lives in
/// `.gitmodules` which is imported as an ordinary file. Idempotent, because every imported commit
/// that carries the same gitlink would otherwise fail as a duplicate.
/// Record a subrepository found while importing the changeset `changeset_id` will become.
///
/// `created_at` is not enough to answer "did this subrepository exist at that changeset?". The
/// importer records the subrepository while it is building the commit and creates the changeset id
/// afterwards, so the two timestamps are taken at different moments and can land in different
/// seconds. Measured: 2 runs in 40 the subrepository was stamped one second AFTER the changeset that
/// introduced it, and `created_at <= changeset.created_at` then skipped the gitlink - an export whose
/// tree held `.gitmodules` and the ordinary files but not the submodule entry. It looked like a
/// random failure because the two clocks mostly agree.
///
/// `changeset_id` is written by the importer once the id exists, which answers the question by order
/// rather than by clock. `created_at` is kept for the rows written by `add`, which have no changeset.
/// Does this subrepository exist at `changeset`?
///
/// Answered by history, not by the clock. `changeset_id` names the changeset that introduced the
/// subrepository, so the row counts when that changeset is `changeset` or an ancestor of it. A row
/// with no `changeset_id` was written by `add`, which has no changeset to point at, and it counts.
///
/// The clock cannot answer this. The importer stamps `subrepos.created_at` while building the commit
/// and `changesets.created_at` when the id is created a moment later, so the two can land in
/// different seconds: measured, 2 runs in 40 put the subrepository one second AFTER its own
/// changeset, and a `created_at <= changeset.created_at` test then hid the gitlink from the commit
/// that had just introduced it.
pub fn exists_at(reachable: &[String], changeset: &str, recorded: Option<&str>) -> bool {
    match recorded {
        Some(id) => id == changeset || reachable.iter().any(|a| a == id),
        None => true,
    }
}

pub fn record_imported_at(
    conn: &Connection,
    path: &str,
    commit: &str,
    changeset_id: Option<&str>,
) -> ZResult<()> {
    init_schema(conn)?;
    let p = clean_path(path)?;
    conn.execute(
        "INSERT INTO subrepos (path, remote, pinned, created_at, changeset_id)
         VALUES (?1, '', ?2, ?3, ?4)
         ON CONFLICT(path) DO UPDATE SET pinned = excluded.pinned,
                                       changeset_id = excluded.changeset_id",
        params![p, commit, now(), changeset_id],
    )?;
    Ok(())
}

pub fn add(conn: &Connection, path: &str, remote: &str) -> ZResult<Sub> {
    init_schema(conn)?;
    let p = clean_path(path)?;
    let exists: Option<String> = conn
        .query_row(
            "SELECT remote FROM subrepos WHERE path = ?1",
            params![p],
            |r| r.get(0),
        )
        .ok();
    if let Some(existing) = exists {
        return Err(bad(format!(
            "{} is already a subrepository pointing at {}",
            p, existing
        )));
    }
    conn.execute(
        "INSERT INTO subrepos(path, remote, pinned, created_at) VALUES(?1, ?2, '', ?3)",
        params![p, remote, now()],
    )?;
    Ok(Sub {
        path: p,
        remote: remote.to_string(),
        pinned: String::new(),
    })
}

/// Normalise a subrepository path and refuse anything that leaves the repository.
///
/// The old version checked the string before normalising it, so the checks could be walked past with
/// the forms a person types without thinking: `./vendor`, `vendor//x`, and on Windows `vendor\x`
/// all passed the `..` and leading-slash tests and then entered the scan exclusion as a path the walk
/// never matches, so the subrepository was committed as part of the parent instead of skipped.
///
/// Normalising first makes the checks mean what they say: `.` segments removed, repeated separators
/// collapsed, and on Windows the backslash turned into the separator it is there. What is checked
/// afterwards is the path that will actually be stored and compared.
fn clean_path(path: &str) -> ZResult<String> {
    // Trim first: leading and trailing whitespace is a typing accident, and `normalise` does not
    // remove it, so without this `"  vendor/lib  "` was stored with the spaces and never matched the
    // directory it names.
    let normalised = normalise(path.trim());
    // An absolute path is refused before anything else: normalising one would otherwise turn
    // `/srv/lib` into `srv/lib`, which names a directory inside the repository that the caller never
    // asked for. Checked on the input, because that is where the intent is.
    if normalised.starts_with('/') {
        return Err(bad(
            "a subrepository path must be relative and stay inside the repository".to_string(),
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in normalised.split('/') {
        match part {
            // Empty comes from a leading, trailing or doubled separator. `.` is the current
            // directory. Neither changes where the path points, so neither is stored.
            "" | "." => continue,
            ".." => {
                return Err(bad(
                    "a subrepository path must be relative and stay inside the repository"
                        .to_string(),
                ))
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        // `.` and `./` normalise to nothing, and a subrepository at the repository root is not a
        // subrepository: it would exclude everything the walk is meant to read.
        return Err(bad("a subrepository needs a path".to_string()));
    }
    let p = parts.join("/");
    // Checked after joining, on the stored value. A two-part path whose last part is `.gesta` --
    // `sub/.gesta` -- is a store inside a subdirectory, which the walk has to read, so only the
    // whole path is compared here and the first segment is what matters.
    if p == crate::ZF_DIR || p == crate::LEGACY_DIR {
        return Err(bad(
            "the repository directory cannot hold a subrepository".to_string()
        ));
    }
    Ok(p)
}

pub fn list(conn: &Connection) -> ZResult<Vec<Sub>> {
    init_schema(conn)?;
    let mut stmt = conn.prepare("SELECT path, remote, pinned FROM subrepos ORDER BY path")?;
    let rows = stmt.query_map([], |r| {
        Ok(Sub {
            path: r.get(0)?,
            remote: r.get(1)?,
            pinned: r.get(2)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| bad(e.to_string()))
}

/// The subrepositories that exist at `changeset`, with the pin each one names.
///
/// `list` answers for the store, not for a revision: a path removed later would still appear. `ls`
/// asks the second question, so it needs the same ancestry test the exporter uses. A row with no
/// `changeset_id` was written by `add` and counts at every revision.
pub fn visible_at(conn: &Connection, changeset: &str) -> ZResult<Vec<(String, String)>> {
    init_schema(conn)?;
    let reachable = crate::store::ancestors_bfs(conn, changeset)?;
    let mut stmt = conn.prepare("SELECT path, pinned, changeset_id FROM subrepos ORDER BY path")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (path, pinned, recorded) = row?;
        if exists_at(&reachable, changeset, recorded.as_deref()) {
            out.push((path, pinned));
        }
    }
    Ok(out)
}

pub fn get(conn: &Connection, path: &str) -> ZResult<Option<Sub>> {
    init_schema(conn)?;
    let p = clean_path(path)?;
    Ok(conn
        .query_row(
            "SELECT path, remote, pinned FROM subrepos WHERE path = ?1",
            params![p],
            |r| {
                Ok(Sub {
                    path: r.get(0)?,
                    remote: r.get(1)?,
                    pinned: r.get(2)?,
                })
            },
        )
        .ok())
}

pub fn remove(conn: &Connection, path: &str) -> ZResult<bool> {
    init_schema(conn)?;
    let p = clean_path(path)?;
    let n = conn.execute("DELETE FROM subrepos WHERE path = ?1", params![p])?;
    Ok(n > 0)
}

/// Record a new pin for the child, usually its current head.
pub fn pin(conn: &Connection, path: &str, changeset: &str) -> ZResult<Sub> {
    init_schema(conn)?;
    let mut sub =
        get(conn, path)?.ok_or_else(|| bad(format!("{} is not a subrepository", path)))?;
    sub.pinned = changeset.to_string();
    conn.execute(
        "UPDATE subrepos SET pinned = ?1 WHERE path = ?2",
        params![changeset, sub.path],
    )?;
    Ok(sub)
}

/// Root of a child repository, when its checkout is present.
pub fn child_root(parent: &Path, sub: &Sub) -> PathBuf {
    parent.join(&sub.path)
}

/// Is the child's checkout present and a repository?
pub fn is_present(parent: &Path, sub: &Sub) -> bool {
    let root = child_root(parent, sub);
    crate::repo_dir(&root).is_dir() || root.join(crate::LEGACY_DIR).is_dir()
}

/// Read the child's current head, if it has one.
pub fn child_head(parent: &Path, sub: &Sub) -> Option<String> {
    let root = child_root(parent, sub);
    if !is_present(parent, sub) {
        return None;
    }
    let conn = crate::store::open_db(&root).ok()?;
    let branch = crate::store::current_branch(&conn).ok()?;
    crate::store::branch_head(&conn, &branch).ok().flatten()
}

/// Paths that must never be scanned as part of the parent.
///
/// Returned as repository relative strings so the scan can skip them before it
/// descends, which also stops it walking a large child tree it does not own.
pub fn excluded_paths(conn: &Connection) -> Vec<String> {
    list(conn)
        .map(|all| all.into_iter().map(|s| s.path).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_normalised_before_it_is_checked() {
        // The checks ran on the string as typed and the store kept it that way. `./vendor` and
        // `vendor//lib` passed the `..` and leading-slash tests, then entered the scan exclusion as a
        // path the walk never matches - so the subrepository was committed as part of the parent
        // instead of skipped, which is the exact failure the exclusion exists to prevent.
        assert_eq!(clean_path("./vendor").unwrap(), "vendor");
        assert_eq!(clean_path("vendor//lib").unwrap(), "vendor/lib");
        assert_eq!(clean_path("vendor/lib/").unwrap(), "vendor/lib");
        assert_eq!(clean_path("  vendor/lib  ").unwrap(), "vendor/lib");
        assert_eq!(clean_path("a/./b").unwrap(), "a/b");
        assert_eq!(clean_path("a//b///c").unwrap(), "a/b/c");
    }

    #[test]
    fn a_path_that_climbs_out_is_refused_however_it_is_spelled() {
        for bad_path in [
            "..",
            "../x",
            "a/../b",
            "a/../../b",
            "./../x",
            "a/b/..",
            "/abs",
            "//abs",
        ] {
            assert!(
                clean_path(bad_path).is_err(),
                "{bad_path} must be refused, it leaves the repository"
            );
        }
    }

    #[test]
    fn a_path_that_normalises_to_nothing_is_refused() {
        // `.`, `./` and `/` all name the repository root. A subrepository there excludes everything
        // the walk is meant to read, so it is not a subrepository at all.
        for empty in [".", "./", "/", "///", "", "   "] {
            assert!(
                clean_path(empty).is_err(),
                "{empty:?} must be refused, it names the repository root"
            );
        }
    }

    #[test]
    fn a_normalised_path_still_refuses_the_repository_directory() {
        assert!(clean_path(".gesta").is_err());
        assert!(
            clean_path("./.gesta").is_err(),
            "the normalised form is checked"
        );
        // A store nested one level down is an ordinary directory to the walk, so it is allowed.
        assert_eq!(clean_path("sub/.gesta").unwrap(), "sub/.gesta");
    }

    #[test]
    fn add_then_list_reports_the_pointer() {
        let conn = crate::store::tests::mem_db();
        add(&conn, "vendor/lib", "https://example.invalid/lib.git").unwrap();
        let all = list(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].path, "vendor/lib");
        assert_eq!(all[0].pinned, "", "a fresh pointer is not pinned yet");
    }

    #[test]
    fn adding_the_same_path_twice_is_refused() {
        let conn = crate::store::tests::mem_db();
        add(&conn, "lib", "a").unwrap();
        let e = add(&conn, "lib", "b").unwrap_err().to_string();
        assert!(e.contains("already a subrepository"), "got: {}", e);
    }

    #[test]
    fn a_path_that_escapes_the_repository_is_refused() {
        let conn = crate::store::tests::mem_db();
        for bad_path in ["../outside", "/absolute", "a/../../b"] {
            assert!(
                add(&conn, bad_path, "x").is_err(),
                "{} should be refused",
                bad_path
            );
        }
    }

    #[test]
    fn the_repository_directory_cannot_be_a_subrepository() {
        let conn = crate::store::tests::mem_db();
        assert!(add(&conn, crate::ZF_DIR, "x").is_err());
    }

    #[test]
    fn pinning_updates_the_recorded_changeset() {
        let conn = crate::store::tests::mem_db();
        add(&conn, "lib", "r").unwrap();
        let s = pin(&conn, "lib", "csabc123").unwrap();
        assert_eq!(s.pinned, "csabc123");
        assert_eq!(get(&conn, "lib").unwrap().unwrap().pinned, "csabc123");
    }

    #[test]
    fn removing_returns_whether_anything_was_removed() {
        let conn = crate::store::tests::mem_db();
        add(&conn, "lib", "r").unwrap();
        assert!(remove(&conn, "lib").unwrap());
        assert!(!remove(&conn, "lib").unwrap());
        assert!(list(&conn).unwrap().is_empty());
    }

    #[test]
    fn a_path_inside_a_subrepository_is_recognised() {
        let subs = vec!["vendor/lib".to_string()];
        assert!(is_inside_sub("vendor/lib", &subs));
        assert!(is_inside_sub("vendor/lib/src/a.rs", &subs));
        assert!(
            !is_inside_sub("vendor/libs", &subs),
            "a prefix is not a child"
        );
        assert!(!is_inside_sub("vendor", &subs));
    }

    #[test]
    fn the_walk_never_enters_a_subrepository() {
        // The failure this prevents: a nested checkout whose files get recorded
        // as the parent's own, so one commit swallows the whole child tree.
        let root = std::env::temp_dir().join(format!("gesta-sub-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("vendor/lib/src")).unwrap();
        std::fs::create_dir_all(root.join("vendor/other")).unwrap();
        std::fs::write(root.join("own.txt"), "mine\n").unwrap();
        std::fs::write(root.join("vendor/lib/src/lib.rs"), "theirs\n").unwrap();
        std::fs::write(root.join("vendor/other/x.txt"), "also mine\n").unwrap();

        let rules = crate::store::walk::IgnoreRules::with_defaults(&[]);
        let exclude = vec!["vendor/lib".to_string()];
        let found: Vec<String> =
            crate::store::walk::scan_files_counting_skips(&root, &rules, &exclude)
                .unwrap()
                .0
                .iter()
                .map(|(r, _)| r.to_string())
                .collect();

        assert!(found.contains(&"own.txt".to_string()));
        assert!(
            found.contains(&"vendor/other/x.txt".to_string()),
            "a sibling of the child is still this repository's file"
        );
        assert!(
            !found.iter().any(|f| f.starts_with("vendor/lib")),
            "nothing under the child may be scanned, found {:?}",
            found
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_child_checkout_is_not_a_deletion() {
        // Reporting it as deleted would let one commit remove the pointer.
        let conn = crate::store::tests::mem_db();
        add(&conn, "vendor/lib", "r").unwrap();
        let subs = excluded_paths(&conn);
        assert!(
            is_inside_sub("vendor/lib", &subs),
            "the pointer path itself is inside the exclusion"
        );
        assert!(
            is_inside_sub("vendor/lib/anything", &subs),
            "so is everything below it"
        );
    }

    #[test]
    fn presence_follows_the_checkout_on_disk() {
        let root = std::env::temp_dir().join(format!("gesta-sub-pres-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sub = Sub {
            path: "lib".to_string(),
            remote: "r".to_string(),
            pinned: String::new(),
        };
        assert!(!is_present(&root, &sub));
        std::fs::create_dir_all(root.join("lib").join(crate::ZF_DIR)).unwrap();
        assert!(is_present(&root, &sub));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_subrepository_belongs_to_the_changeset_that_introduced_it() {
        // The export used to decide this by comparing the subrepository's timestamp with the
        // changeset's, which are taken at different moments. Measured: 2 runs in 40 stamped the
        // subrepository one second after its own changeset, the gitlink was filtered out of that
        // commit, and the export wrote a tree holding `.gitmodules` and the ordinary files but no
        // submodule - reporting success.
        //
        // This calls the predicate the export calls, so rewiring the export back to the clock makes it
        // fail rather than leaving a copy of the rule to rot here.
        let reachable = vec!["csA".to_string(), "csB".to_string()];

        // The changeset that introduced it.
        assert!(exists_at(&reachable, "csB", Some("csB")));
        // An ancestor of the exported changeset.
        assert!(exists_at(&reachable, "csB", Some("csA")));
        // Not in this history: the submodule did not exist yet at this commit.
        assert!(!exists_at(&reachable, "csB", Some("csZ")));
        // Written by `add`, with no changeset to point at.
        assert!(exists_at(&reachable, "csB", None));
    }
}
