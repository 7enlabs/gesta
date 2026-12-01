//! The store tier.
//! SQLite storage: schema, compressed object store, refs, graph queries.

pub mod cache;
pub mod content;
pub mod delta;
pub mod delta_pack;
/// The same view on Linux, with the driver that platform has.
#[cfg(target_os = "linux")]
pub mod fuse_mount;
pub mod gitobj;
pub mod pack;
pub mod packfile;
pub mod sidecar;
pub mod sparse;
pub mod treeindex;
#[cfg(windows)]
pub mod vfs;
pub mod walk;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::{bad, now, repo_db, ZResult};

pub fn db_path(root: &Path) -> PathBuf {
    repo_db(root)
}

/// The on-disk shape this build expects.
///
/// Bump this whenever a table, column or index is added to `init_schema` or `migrate`. A database
/// stamped with an older value runs the migration body once; one stamped with this value skips it.
/// Forgetting to bump it does not corrupt anything, but a repository created by an older build keeps
/// paying the migration cost on every open.
const SCHEMA_VERSION: i64 = 1;

pub fn open_db(root: &Path) -> ZResult<Connection> {
    let conn = Connection::open(db_path(root))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout=30000;",
    )?;
    Ok(conn)
}

/// The repository root, derived from the database file a connection was opened on.
///
/// The path is `<root>/.gesta/gesta.db`, so the grandparent of the file is the root. A connection that
/// was never named a file, as in the unit tests' in-memory database, has no root and returns `None`,
/// which callers treat as "keep the object inline".
pub(crate) fn db_root(conn: &Connection) -> Option<std::path::PathBuf> {
    let path = conn.path()?;
    let dir = std::path::Path::new(path).parent()?; // .gesta
    dir.parent().map(|p| p.to_path_buf()) // the repository
}

/// Is this error SQLite refusing a write because another connection holds the
/// write lock?
pub fn is_busy(e: &rusqlite::Error) -> bool {
    match e {
        rusqlite::Error::SqliteFailure(f, _) => {
            matches!(
                f.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
        }
        _ => false,
    }
}

/// Run `f`, retrying while SQLite reports the database as busy.
///
/// `busy_timeout` covers a reader waiting for a writer. It does not cover two
/// writers arriving at once from different processes: SQLite returns SQLITE_BUSY
/// immediately for a write-write conflict when a transaction has already started
/// reading. Retrying with a growing pause is what makes concurrent commits work;
/// without it, 20 parallel commits produced 19 failures.
pub fn with_retry<T>(mut f: impl FnMut() -> ZResult<T>) -> ZResult<T> {
    let mut paused = std::time::Duration::from_millis(5);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                let busy = e
                    .downcast_ref::<rusqlite::Error>()
                    .map(is_busy)
                    .unwrap_or(false);
                if !busy || std::time::Instant::now() >= deadline {
                    return Err(e);
                }
                std::thread::sleep(paused);
                paused = (paused * 2).min(std::time::Duration::from_millis(250));
            }
        }
    }
}

// Schema and migration: moved to `store/schema.rs` (#379). Re-exported so `store::init_schema`,
// `store::migrate` and `store::table_columns` keep working at every call site.
mod schema;
pub use schema::*;

// object store: moved to `store/objects.rs` (#379). Re-exported so every `store::put_object`
// and `store::get_object` call site keeps working unchanged.
mod objects;
pub use objects::*;

pub fn object_store_bytes(conn: &Connection) -> ZResult<(i64, i64)> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(size),0), COALESCE(SUM(LENGTH(content)),0) FROM objects",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

// repo state.

/// Which digest this repository names its objects with.
///
/// A gesta repository keeps no `.git/config` - the whole store is a database and a directory of
/// objects - so `Repo::open` cannot answer this and the served protocol would always claim SHA-1. The
/// answer belongs in the store beside the branch name, and defaults to `Sha1` so every repository
/// written before this existed keeps its meaning.
pub fn hash_kind(conn: &Connection) -> ZResult<gitobj::HashKind> {
    match get_state(conn, "object_format")?.as_deref() {
        Some("sha256") => Ok(gitobj::HashKind::Sha256),
        _ => Ok(gitobj::HashKind::Sha1),
    }
}

/// Record the format this repository's object names use.
pub fn set_hash_kind(conn: &Connection, kind: gitobj::HashKind) -> ZResult<()> {
    set_state(conn, "object_format", kind.as_str())
}

pub fn get_state(conn: &Connection, key: &str) -> ZResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM repo_state WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

pub fn set_state(conn: &Connection, key: &str, value: &str) -> ZResult<()> {
    conn.execute(
        "INSERT INTO repo_state(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn current_branch(conn: &Connection) -> ZResult<String> {
    // The branch belongs to the working tree, not to the store. Two trees can share one store - a
    // linked worktree is exactly that - and each holds a different branch, so a single row in the
    // shared state can only ever describe one of them. Whichever tree this process is working in
    // records its branch before anything reads it, and that answer wins.
    //
    // Falling back to the store keeps every existing repository reading as it did: a repository with
    // one tree never writes the per-tree value, so this branch of the code is the only one it takes.
    if let Some(name) = WORKTREE_BRANCH.get() {
        return Ok(name.clone());
    }
    Ok(get_state(conn, "current_branch")?.unwrap_or_else(|| "main".to_string()))
}

/// The branch the working tree of this process holds, when it differs from the store's.
static WORKTREE_BRANCH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Point the rest of this process at the branch a particular working tree holds.
///
/// Called once, at startup, after the repository root is known. A second call is ignored rather than
/// panicking: a process has one working tree, and the first answer is the true one.
pub fn set_worktree_branch(branch: &str) {
    let _ = WORKTREE_BRANCH.set(branch.to_string());
}

// graph.

// Ancestry queries: moved to `store/graph.rs` (#379). Re-exported so `store::ancestors`,
// `store::merge_base` and the rest keep working.
mod graph;
use graph::parents_of;
pub use graph::*;

/// Build the `IN (?, ?, ...)` placeholder list for `n` bound values.
///
/// The only reason any query in this program is assembled with `format!` is that
/// SQLite has no placeholder for "a list". Nothing from a caller is ever
/// interpolated: this returns question marks and nothing else, and every value
/// travels through `params!`. Keeping it in one function means an audit has one
/// place to look instead of a regex over the whole crate.
pub fn in_placeholders(n: usize) -> String {
    if n == 0 {
        // `IN ()` is a syntax error, so an empty list must match nothing.
        return "NULL".to_string();
    }
    vec!["?"; n].join(",")
}

/// Resolve a revision name to a changeset id.
///
/// A person writes `main:file.txt`, an agent sends `{"rev":"main"}`, and both
/// mean "the head of that branch". A changeset id means that changeset. Trying
/// the branch first and the id second covers both, and returning `None` lets the
/// caller produce one clear error instead of two nested ones.
///
/// This existed as a bug first: `show main:x` passed the branch name into a
/// function that only walked changesets, so a file that was plainly in the head
/// tree was reported missing.
/// Resolve a `vN` version label for a path.
///
// Version label resolution: moved to `store/version.rs` (#379). Re-exported so
// `store::resolve_version_label`, `store::resolve_version_for_path`,
// `store::resolve_rev` keep working.
mod version;
pub use version::*;

/// Content hash for `path` as of `changeset`, walking its ancestry.
///
/// `changeset_files` is the source of truth, not `file_versions`: a deletion
/// writes a row with `new_hash IS NULL` and no version row, so a lookup that
/// only consulted versions would resurrect deleted files. This is the same rule
/// `tree_at` follows.
pub fn hash_at_point(conn: &Connection, path: &str, changeset: &str) -> ZResult<Option<String>> {
    // Same boundary as `latest_hash` and `write_safe`, on the path that `show` takes. Without it the
    // three disagreed: a planted row named `../../pwned.txt` was refused by `ls`, `checkout`,
    // `restore` and `export` but still printed by `show`, so a read handed back content for a path no
    // write would place.
    if !crate::support::paths::is_repo_relative(path) {
        return Err(bad(format!(
            "{}: a tracked path must be relative and stay inside the repository. Refused: it is \
             absolute, climbs out, or is malformed.",
            path
        )));
    }
    let reachable = ancestors(conn, changeset)?;
    if reachable.is_empty() {
        return Ok(None);
    }
    let placeholders = in_placeholders(reachable.len());
    let sql = format!(
        "SELECT cf.new_hash FROM changeset_files cf
         JOIN changesets cs ON cs.id = cf.changeset_id
         WHERE cf.path = ? AND cf.changeset_id IN ({})
         ORDER BY cs.created_at DESC, cs.rowid DESC LIMIT 1",
        placeholders
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(reachable.len() + 1);
    params.push(&path);
    for id in &reachable {
        params.push(id);
    }
    // A row with a NULL new_hash means the path was deleted at that point, and
    // returning None is exactly right for that case.
    let found: Option<Option<String>> = stmt
        .query_row(params.as_slice(), |r| r.get::<_, Option<String>>(0))
        .optional()?;
    Ok(found.flatten())
}

/// Latest committed content hash for `path` on `branch`.
pub fn latest_hash(conn: &Connection, path: &str, branch: &str) -> ZResult<Option<String>> {
    // The same boundary as `write_safe`, on the read side. A tree entry is data, and a row naming
    // `../../x` is one that no checkout may place; reading it back as if it were a tracked path makes
    // the read and the write disagree about what exists, which is how a file that cannot be written
    // can still be printed. Refused rather than looked up, so the answer names the path.
    if !crate::support::paths::is_repo_relative(path) {
        return Err(bad(format!(
            "{}: a tracked path must be relative and stay inside the repository. Refused: it is \
             absolute, climbs out, or is malformed.",
            path
        )));
    }
    match branch_head(conn, branch)? {
        Some(head) => hash_at_point(conn, path, &head),
        None => Ok(None),
    }
}

// Branch head management: moved to `store/branch_head.rs` (#379). Re-exported so
// `store::branch_head`, `store::set_branch_head`, `store::gc` keep working.
mod branch_head;
pub use branch_head::*;

/// How many objects the store holds. Used by `gc` to report what it did.
#[cfg(test)]
pub fn object_count(conn: &Connection) -> ZResult<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))?)
}

/// Collect every object reachable from the repository state, and delete the rest.
///
// Garbage collection: moved to `store/gc.rs` (#379). Re-exported so `store::gc` keeps working.
mod gc;
pub use gc::*;

/// Every path a changeset's tree holds, with its hash, sorted by path.
///
/// Lives here rather than beside the other tree helpers because everything it reads is in this
/// module: `ancestors_bfs`, `in_placeholders`, the changeset_files query. It sat in `repo` instead,
/// which made `store` call up into `repo` while `repo` called down into `store`. That cycle is
/// invisible to the compiler, because this is one crate.
/// The integrity questions `fsck` asks about a store, without a working tree.
///
/// `verify` used to promise "the same integrity questions `fsck` runs" and then ask two of them:
/// `PRAGMA integrity_check` and whether the `changesets` table exists (#81). A backup can pass both
/// and still be unusable - a `changeset_files` row pointing at an object that is not in the file
/// restores into a repository that cannot check anything out, and the restore has already moved the
/// live store aside by then.
///
/// This is the part of `fsck` that needs no filesystem: every referenced object exists, every parent
/// exists (a shallow boundary is not damage), every branch head exists, every sidecar object has its
/// file, and every branch's stored tree equals a rebuild from history. The working-tree check stays in
/// `fsck`, because a backup file has no working tree.
// Integrity check: moved to `store/integrity.rs` (#379). Re-exported so `store::integrity_problems` keeps working.
mod integrity;
pub use integrity::*;

// Tree queries: moved to `store/tree.rs` (#379). Re-exported so `store::tree_at`,
// `store::tree_at_with_mode` keep working.
mod tree;
pub use tree::*;

/// Whether a table exists.
///
/// `gc` reads tables that only exist once their feature has been used, and preparing a statement
/// against a table that is not there is an error rather than an empty result.
pub(crate) fn table_exists(conn: &Connection, name: &str) -> ZResult<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

#[cfg(test)]
thread_local! {
    /// Statements counted on this thread since the last `statements_during_for_test` began.
    ///
    /// Per thread, not per process. It used to be a `static AtomicUsize` with a comment claiming
    /// "these tests run one at a time under the harness's default serialisation of a single test
    /// thread". That is not true: `cargo test` runs test functions in parallel, and two tests that
    /// count statements then share one counter. Each sees the other's statements, and the two count
    /// tests in `repo` (`committing_one_edit_reads_the_parent_table_once_whatever_the_tree_size` and
    /// `committing_after_a_long_history_runs_the_same_statements`) failed together in one CI run
    /// while passing eleven runs in a row locally - the shape of a race, not of a regression.
    ///
    /// SQLite calls the trace callback on the thread that runs the statement, and a test runs its
    /// closure on its own thread, so a thread local is exactly the scope the claim needs.
    pub(crate) static STATEMENT_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count the SQLite statements `f` runs against `conn`.
///
/// `write-flat`'s property is about `commit_one`, which lives in `repo`, so that count test has to be
/// written there. Exposing one counter beats copying it: two copies means two places to get the
/// `trace_v2` signature wrong, and they drift.
///
/// `SQLITE_TRACE_STMT` fires when a prepared statement begins running, so a prepared-and-reused
/// statement counts once per execution - which is the quantity the claim is about.
#[cfg(test)]
pub(crate) fn statements_during_for_test(
    conn: &mut Connection,
    f: impl FnOnce(&Connection),
) -> usize {
    use std::cell::Cell;
    // A `fn` item, not a capturing closure: `trace_v2` wants `FnMut` over a borrowed event and a
    // capturing closure fails the "general enough" bound.
    fn count_one(_event: rusqlite::trace::TraceEvent<'_>) {
        STATEMENT_COUNT.with(|c| c.set(c.get() + 1));
    }
    STATEMENT_COUNT.with(|c| c.set(0));
    conn.trace_v2(
        rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
        Some(count_one as fn(rusqlite::trace::TraceEvent<'_>)),
    )
    .unwrap();
    f(conn);
    conn.trace_v2(
        rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
        None::<fn(rusqlite::trace::TraceEvent<'_>)>,
    )
    .unwrap();
    let _ = Cell::new(0);
    STATEMENT_COUNT.with(|c| c.get())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    // The object store moved to a sibling module (#379). `store` re-exports it, so `super::*`
    // already brings `delta_depth` and the rest into scope; naming the module again is redundant.

    /// Every source file in this tier, for the check that reads them.
    ///
    /// Spelled out because `include_str!` is the only way to read a file at compile time and it takes a
    /// literal path. Adding a module here means adding a line, and forgetting to means the new file is
    /// the one that gets the cycle - which is why the test also checks the count against the declarations
    /// in mod.rs.

    #[test]
    fn integrity_problems_reports_an_object_whose_bytes_no_longer_hash_to_its_name() {
        // #335: `objects.hash` was trusted as an identifier and never re-derived, so replacing an
        // object's bytes left the row, the changeset, the signature and every reader untouched -
        // `show`, `verify`, `fsck` and `checkout` all reported success while serving altered content,
        // and `backup` shipped the altered store to a machine that verified it again.
        let conn = mem_db();
        let hash = put_object(&conn, "noi-dung-goc\n").unwrap();

        // Positive control first: an untouched store is clean.
        let clean = integrity_problems(&conn, None).unwrap();
        assert!(
            clean.is_empty(),
            "an untouched store must report no problems: {clean:?}"
        );

        // Now alter the stored bytes and leave every hash column alone, which is exactly the shape
        // an attacker with write access to the database would produce.
        let blob: Vec<u8> = conn
            .query_row(
                "SELECT content FROM objects WHERE hash = ?1",
                params![hash],
                |r| r.get(0),
            )
            .unwrap();
        let compressed: i64 = conn
            .query_row(
                "SELECT compressed FROM objects WHERE hash = ?1",
                params![hash],
                |r| r.get(0),
            )
            .unwrap();
        let raw = if compressed == 1 {
            crate::store::decompress_bytes(&blob).unwrap()
        } else {
            blob
        };
        let altered = String::from_utf8(raw).unwrap().replace("goc", "DA-SUA");
        conn.execute(
            "UPDATE objects SET content = ?1 WHERE hash = ?2",
            params![altered.as_bytes(), hash],
        )
        .unwrap();

        let problems = integrity_problems(&conn, None).unwrap();
        assert_eq!(
            problems.len(),
            1,
            "exactly one problem must be reported: {problems:?}"
        );
        assert!(
            problems[0].contains("CORRUPT object"),
            "the problem must be named as corruption: {}",
            problems[0]
        );
        assert!(
            problems[0].contains(&hash),
            "the problem must name the object so a user can find it: {}",
            problems[0]
        );

        // And the reader refuses them. This assertion used to be the opposite - it pinned the
        // defect in place by asserting that the altered bytes were served without complaint, with a
        // comment explaining that detection therefore had to be explicit. That was true while nothing
        // re-derived a hash on a read, and keeping it after the read path was fixed would have made
        // the test demand the bug back.
        //
        // A command that serves content has to know the content is the thing it was asked for.
        // Otherwise `verify` exit 0 and `checkout` writing the file both report a store that is
        // demonstrably damaged as healthy, which is the shape #454 was filed for.
        let e = get_object_bytes(&conn, &hash).unwrap_err().to_string();
        assert!(
            e.contains("does not match its name"),
            "the read must refuse altered bytes and say why: {e}"
        );
        assert!(
            e.contains(&hash[..16.min(hash.len())]),
            "and name the object: {e}"
        );
    }

    #[test]
    fn a_body_written_as_bytes_is_compressed_when_that_saves_space() {
        // The defect: `put_object_bytes_for` wrote `compressed = 0` and stored the body raw, while
        // `put_object_against` compressed. Commits go through the latter, so nothing looked wrong -
        // but `git import` and `forge pull` go through the former, and importing jquery/jquery
        // produced a 337 MB store from a 37 MB pack with `(0, 13489)` from
        // `select compressed, count(*) from objects`. Not one object compressed.
        //
        // Repetitive text, because that is what a source file is: a zlib stream over it is a small
        // fraction of the input, so the assertion is unambiguous.
        let conn = mem_db();
        let body = "fn a_long_function_name_that_repeats() {\n    return 0;\n}\n".repeat(200);
        let h = put_object_bytes(&conn, body.as_bytes()).unwrap();

        let (stored, compressed, size): (Vec<u8>, i64, i64) = conn
            .query_row(
                "SELECT content, compressed, size FROM objects WHERE hash = ?1",
                rusqlite::params![h],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(compressed, 1, "a 200-line body must compress");
        assert!(
            (stored.len() as i64) < size / 4,
            "the row holds {} bytes for a {size} byte body: it is not compressed",
            stored.len()
        );
        // And it still reads back exactly, which is the only thing that makes the saving worth having.
        let back = get_object_bytes(&conn, &h).unwrap();
        assert_eq!(back, body.as_bytes(), "the round trip is unchanged");
    }

    #[test]
    fn a_body_that_compresses_bigger_is_stored_raw() {
        // The other side of the same decision. A zlib stream carries a header and a trailer, so a
        // three byte body grows. Writing the larger stream would make every small file cost more for
        // nothing, which is why the comparison is done rather than a size threshold guessed at.
        let conn = mem_db();
        let h = put_object_bytes(&conn, &[1u8, 2, 3]).unwrap();
        let (compressed, size): (i64, i64) = conn
            .query_row(
                "SELECT compressed, size FROM objects WHERE hash = ?1",
                rusqlite::params![h],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(compressed, 0, "three bytes do not compress");
        assert_eq!(size, 3, "the recorded size is the body's, not the row's");
        assert_eq!(get_object_bytes(&conn, &h).unwrap(), vec![1u8, 2, 3]);
    }

    #[test]
    fn integrity_problems_is_silent_about_a_store_it_cannot_fault() {
        // The other half of a useful check: it must not cry wolf. Several objects, a binary blob, an
        // empty file and a long text all hash to their names, and the check has to agree.
        let conn = mem_db();
        let bodies: Vec<Vec<u8>> = vec![
            b"plain text\n".to_vec(),
            b"".to_vec(),
            vec![0u8, 159, 146, 150, 255, 0, 12],
            "a".repeat(200_000).into_bytes(),
        ];
        for body in &bodies {
            let h = put_object_bytes(&conn, body).unwrap();
            assert_eq!(h, hash_bytes(body), "the fixture itself must be honest");
        }
        let problems = integrity_problems(&conn, None).unwrap();
        assert!(
            problems.is_empty(),
            "no object was altered, so nothing may be reported: {problems:?}"
        );
    }

    #[test]
    fn a_delta_that_cannot_be_recorded_leaves_no_half_written_object() {
        // #116: the `objects` row and its `deltas` row were two statements outside a transaction. A
        // failure between them left the hash present with an empty body and no delta to rebuild it,
        // so every later read of that hash failed as corrupt and the content was unreachable.
        //
        // The trigger refuses the `deltas` insert, which is exactly that failure point.
        let conn = crate::store::tests::mem_db();
        // A body long enough that a compressed whole object is far bigger than a one-line delta, so
        // the delta path is chosen and the margin is met.
        let base: String = (0..400)
            .map(|i| format!("line {i} of the base\n"))
            .collect();
        put_object(&conn, &base).unwrap();

        conn.execute_batch(
            "CREATE TRIGGER fail_delta BEFORE INSERT ON deltas
             BEGIN SELECT RAISE(ABORT, 'forced delta failure'); END",
        )
        .unwrap();

        // Close enough to the base that the delta path is taken and the margin is met.
        let edited = base.replace("line 200 of the base", "line 200 was CHANGED");
        let err = put_object_against(&conn, &edited, Some(&hash_content(&base)))
            .expect_err("the trigger must fail the write");
        assert!(
            format!("{err}").contains("forced delta failure"),
            "the trigger's own error must surface, got: {err}"
        );

        // The hash is either absent, or present and readable. What it must not be is present with
        // nothing behind it, which is the state the bug created.
        let h = hash_content(&edited);
        let row: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM objects WHERE hash = ?1",
                rusqlite::params![h],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        if row.is_some() {
            let body = get_object_bytes(&conn, &h)
                .expect("a recorded hash must be readable, not a bodyless row");
            assert_eq!(String::from_utf8_lossy(&body), edited);
        }
    }

    #[test]
    fn hash_file_matches_hash_bytes_on_the_same_content() {
        // The streaming hash exists so a large file never has to be resident. It has to agree with
        // `hash_bytes` exactly or an object stored by one path would be unfindable by the other,
        // and the two are deliberately written differently: one whole-buffer, one block loop.
        let dir = std::env::temp_dir().join(format!("gesta-hashfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.bin");
        // Spans several read blocks so the loop is exercised more than once.
        let body: Vec<u8> = (0..(5u32 << 20)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&p, &body).unwrap();
        assert_eq!(
            hash_file(&p).unwrap(),
            hash_bytes(&body),
            "the block hash and the whole-buffer hash disagreed, so an object would be stored under one name and looked for under another"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storing_a_large_file_from_disk_round_trips_and_keeps_the_body_out_of_the_row() {
        // `put_object_from_file` is the path a large asset takes. Two things can go wrong that no
        // other test would see: the copy can truncate, and the row can end up carrying the body
        // instead of a sidecar pointer, which is the memory the whole path exists to avoid.
        //
        // The connection is opened on a file rather than in memory because the sidecar root is
        // derived from the database path: an in-memory connection has no root, so the function
        // would fall back to reading the file whole and the test would pass without ever
        // exercising the block copy.
        let dir = std::env::temp_dir().join(format!("gesta-putfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = Connection::open(dir.join(".gesta").join("gesta.db")).unwrap();
        init_schema(&conn).unwrap();

        let p = dir.join("big.bin");
        let body: Vec<u8> = (0..(5u32 << 20)).map(|i| (i % 241) as u8).collect();
        std::fs::write(&p, &body).unwrap();
        let hash = hash_file(&p).unwrap();

        let stored = put_object_from_file(&conn, &p, &hash, body.len() as u64).unwrap();
        assert_eq!(stored, hash, "storing from a file changed the hash");
        assert_eq!(
            get_object_bytes(&conn, &hash).unwrap(),
            body,
            "the body read back differed from what was on disk, so the block copy lost or reordered bytes"
        );
        let (size, sidecar): (i64, Option<i64>) = conn
            .query_row(
                "SELECT size, sidecar FROM objects WHERE hash = ?1",
                params![hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            size as usize,
            body.len(),
            "the recorded size was not the body's"
        );
        assert_eq!(
            sidecar,
            Some(1),
            "a 5 MB body was not sent to a sidecar, so it was held in the row this path exists to keep free"
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_storage_layer_does_not_call_up_into_the_repository_layer() {
        // A cycle inside one crate is invisible to the compiler: `store` calling `repo` while `repo`
        // calls `store` builds cleanly and only shows up by reading use lines.
        //
        // This reads every file in the tier, discovered from the declarations in this file rather
        // than from a list written out by hand. The hand-written version was wrong the moment it was
        // committed - it was missing `vfs.rs` - and would have failed silently in exactly the case it
        // exists for. A guard that needs updating alongside the thing it guards is a guard that stops
        // guarding without saying so.
        let upward = concat!("crate", "::repo", "::");
        let fixture = concat!("crate", "::repo", "::tests");
        // A test that checks what the storage layer wrote may read it back through the layer above,
        // because a test is not a caller of the product. Named explicitly so adding one is a
        // deliberate act that shows up in review, rather than a pattern that silently permits it.
        let test_readback = concat!("use crate", "::repo", "::committed_tree;");

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store");
        let mut checked = 0usize;
        let mut offenders: Vec<String> = Vec::new();

        let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("cannot read {}: {}", dir.display(), e))
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("rs"))
            .collect();
        paths.sort();

        assert!(
            paths.len() >= 10,
            "found only {} source file(s) in {}, so this check is reading the wrong directory",
            paths.len(),
            dir.display()
        );

        for path in paths {
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {}: {}", path.display(), e));
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
            checked += 1;
            for (n, line) in src.lines().enumerate() {
                if line.contains(upward) && !line.contains(fixture) && !line.contains(test_readback)
                {
                    offenders.push(format!("{}:{}: {}", name, n + 1, line.trim()));
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "the storage layer reaches up into repo ({} files read):\n  {}",
            checked,
            offenders.join("\n  ")
        );
    }

    fn gc_disk_repo(label: &str) -> (Connection, PathBuf) {
        let root = std::env::temp_dir().join(format!("gesta-gc-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".gesta")).unwrap();
        let conn = open_db(&root).unwrap();
        init_schema(&conn).unwrap();
        (conn, root)
    }

    #[test]
    fn gc_reclaims_dead_sidecars_and_preserves_live_bytes() {
        let (conn, root) = gc_disk_repo("sidecars");
        let live = vec![7; sidecar::INLINE_LIMIT];
        let dead = vec![9; sidecar::INLINE_LIMIT];
        let kept = put_object_bytes(&conn, &live).unwrap();
        let removed = put_object_bytes(&conn, &dead).unwrap();
        conn.execute(
            "INSERT INTO snapshot_objects(path, hash) VALUES('live.bin', ?1)",
            params![kept],
        )
        .unwrap();
        assert_eq!(sidecar::stats(&root), (2, (live.len() + dead.len()) as u64));
        assert_eq!(gc(&conn).unwrap(), 1);
        assert!(!sidecar::path_for(&root, &removed).unwrap().exists());
        assert_eq!(sidecar::stats(&root), (1, live.len() as u64));
        assert_eq!(get_object_bytes(&conn, &kept).unwrap(), live);
        assert_eq!(gc(&conn).unwrap(), 0);
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gc_accepts_missing_dead_sidecars_but_reports_removal_errors() {
        let (conn, root) = gc_disk_repo("sidecar-errors");
        let hash = put_object_bytes(&conn, &vec![3; sidecar::INLINE_LIMIT]).unwrap();
        let path = sidecar::path_for(&root, &hash).unwrap();
        std::fs::remove_file(&path).unwrap();
        // A directory at the object path fails removal on Linux and Windows, even as root.
        std::fs::create_dir(&path).unwrap();
        assert!(gc(&conn).is_err());
        assert_eq!(
            object_count(&conn).unwrap(),
            1,
            "keep the row so cleanup can retry"
        );
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(gc(&conn).unwrap(), 1);
        assert_eq!(gc(&conn).unwrap(), 0);
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gc_waits_for_a_writer_before_deleting_sidecars() {
        let (conn, root) = gc_disk_repo("writer");
        let body = vec![5; sidecar::INLINE_LIMIT];
        let hash = put_object_bytes(&conn, &body).unwrap();
        let writer = open_db(&root).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "INSERT INTO snapshot_objects(path, hash) VALUES('pending.bin', ?1)",
                params![hash],
            )
            .unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        assert!(
            gc(&conn).is_err(),
            "GC must not use a stale live set while a writer owns the lock"
        );
        assert_eq!(get_object_bytes(&conn, &hash).unwrap(), body);
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(gc(&conn).unwrap(), 0);
        assert_eq!(get_object_bytes(&conn, &hash).unwrap(), body);
        drop(writer);
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gc_drops_empty_groups_but_preserves_partially_live_groups() {
        let conn = mem_db();
        let hashes: Vec<String> = (0..50)
            .map(|i| {
                let text: String = (0..100)
                    .map(|j| format!("group member {i} source line {j}\n"))
                    .collect();
                put_object(&conn, &text).unwrap()
            })
            .collect();
        assert_eq!(pack::repack(&conn).unwrap(), (1, 50));
        let kept = &hashes[0];
        let bytes = get_object_bytes(&conn, kept).unwrap();
        conn.execute(
            "INSERT INTO snapshot_objects(path, hash) VALUES('member.txt', ?1)",
            params![kept],
        )
        .unwrap();
        assert_eq!(gc(&conn).unwrap(), 49);
        assert_eq!(pack::group_stats(&conn).unwrap().0, 1);
        assert_eq!(get_object_bytes(&conn, kept).unwrap(), bytes);
        conn.execute("DELETE FROM snapshot_objects", []).unwrap();
        assert_eq!(gc(&conn).unwrap(), 1);
        assert_eq!(pack::group_stats(&conn).unwrap(), (0, 0, 0));
        assert_eq!(gc(&conn).unwrap(), 0);
    }

    #[test]
    fn gc_preserves_snapshot_objects() {
        let conn = mem_db();
        let kept = put_object(&conn, "shallow snapshot body").unwrap();
        conn.execute(
            "INSERT INTO snapshot_objects(path, hash) VALUES('shallow.txt', ?1)",
            params![kept],
        )
        .unwrap();
        put_object(&conn, "unreachable snapshot neighbour").unwrap();
        assert_eq!(gc(&conn).unwrap(), 1);
        assert_eq!(get_object(&conn, &kept).unwrap(), "shallow snapshot body");
        assert_eq!(gc(&conn).unwrap(), 0);
    }

    #[test]
    fn gc_preserves_transitive_delta_bases() {
        let conn = mem_db();
        let base: String = (0..500)
            .map(|n| format!("unique source line {n:08}\n"))
            .collect();
        let middle = format!("{base}middle edit\n");
        let tip = format!("{middle}final edit\n");
        let h0 = put_object(&conn, &base).unwrap();
        let h1 = put_object_against(&conn, &middle, Some(&h0)).unwrap();
        let h2 = put_object_against(&conn, &tip, Some(&h1)).unwrap();
        assert_eq!(
            delta_depth(&conn, &h2).unwrap(),
            2,
            "fixture needs two real deltas"
        );
        crate::repo::tests::commit_files(&conn, "gc-delta", "gc delta", &[("tip.txt", &tip)]);
        put_object(&conn, "unreachable unrelated body").unwrap();
        assert_eq!(gc(&conn).unwrap(), 1);
        assert_eq!(get_object(&conn, &h0).unwrap(), base);
        assert_eq!(get_object(&conn, &h1).unwrap(), middle);
        assert_eq!(get_object(&conn, &h2).unwrap(), tip);
        assert_eq!(gc(&conn).unwrap(), 0);
    }

    #[test]
    fn gc_terminates_on_a_reachable_delta_cycle() {
        let conn = mem_db();
        let h0 = put_object(&conn, "cycle first body").unwrap();
        let h1 = put_object(&conn, "cycle second body").unwrap();
        for (hash, base) in [(&h0, &h1), (&h1, &h0)] {
            conn.execute(
                "INSERT INTO deltas(hash, base, payload, created_at) VALUES(?1, ?2, X'', 0)",
                params![hash, base],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO snapshot_objects(path, hash) VALUES('cycle.txt', ?1)",
            params![h0],
        )
        .unwrap();
        // The fixture is corrupt; GC must terminate without deleting either live dependency.
        assert_eq!(gc(&conn).unwrap(), 0);
        assert_eq!(object_count(&conn).unwrap(), 2);
    }

    #[test]
    fn gc_collects_unreachable_delta_chains() {
        let conn = mem_db();
        let base: String = (0..500)
            .map(|n| format!("unique orphan line {n:08}\n"))
            .collect();
        let h0 = put_object(&conn, &base).unwrap();
        let h1 = put_object_against(&conn, &format!("{base}orphan edit\n"), Some(&h0)).unwrap();
        assert_eq!(delta_depth(&conn, &h1).unwrap(), 1);
        assert_eq!(gc(&conn).unwrap(), 2);
        assert_eq!(object_count(&conn).unwrap(), 0);
    }

    #[test]
    fn gc_removes_unreachable_objects() {
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-gc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        crate::repo::tests::commit_files(&conn, "gc1", "gc1", &[("a.txt", "v1\n")]);
        set_branch_head(&conn, "main", "gc1").unwrap();
        set_state(&conn, "current_branch", "main").unwrap();

        // An object nothing points at.
        put_object(&conn, "unreachable content").unwrap();
        let before = object_count(&conn).unwrap();

        let deleted = gc(&conn).unwrap();
        assert_eq!(deleted, 1, "the unreachable object was not removed");
        assert_eq!(object_count(&conn).unwrap() + deleted as i64, before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn last_deletion_tells_a_dropped_file_from_one_that_never_existed() {
        // `show` answered "does not exist at main" for both, so a reader who deleted a file last week
        // read it as a typo. A delete is a row with `new_hash IS NULL`, which is the difference.
        let conn = mem_db();
        let h = put_object(&conn, "g\n").unwrap();
        for (id, ts) in [("cs1", 100i64), ("cs2", 200i64)] {
            conn.execute(
                "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
                 VALUES(?1, 'm', 'a', ?2, 'committed', NULL, 'main')",
                rusqlite::params![id, ts],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs1', 'gone.txt', NULL, ?1)",
            rusqlite::params![h],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs2', 'gone.txt', ?1, NULL)",
            rusqlite::params![h],
        )
        .unwrap();

        let got = last_deletion(&conn, "gone.txt").unwrap();
        assert_eq!(
            got.map(|(cs, _)| cs),
            Some("cs2".to_string()),
            "the delete row must be found, and the LATEST one when there are several"
        );
        assert_eq!(
            last_deletion(&conn, "never.txt").unwrap(),
            None,
            "a path with no delete row must not be reported as deleted"
        );
        // A path that was only ever ADDED has no delete row, so the answer must be None. This is the
        // assertion that fails when `new_hash IS NULL` is dropped: the ordering alone still picks
        // "cs2" for `gone.txt`, so a test that only looks at a deleted path proves nothing about the
        // predicate. Measured: with the predicate removed, the rest of this test still passed.
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs1', 'added-only.txt', NULL, ?1)",
            rusqlite::params![h],
        )
        .unwrap();
        assert_eq!(
            last_deletion(&conn, "added-only.txt").unwrap(),
            None,
            "a path that was only ever added has not been deleted"
        );
        assert_eq!(last_deletion(&conn, "gone.txt").unwrap().unwrap().1, 200);
    }

    #[test]
    fn hash_is_stable_and_distinct() {
        assert_eq!(hash_content("abc"), hash_content("abc"));
        assert_ne!(hash_content("abc"), hash_content("abd"));
        assert_eq!(hash_content("").len(), 64);
    }

    #[test]
    fn object_store_roundtrip_is_compressed_and_deduped() {
        let conn = mem_db();
        let text = "line of text\n".repeat(500);
        let a = put_object(&conn, &text).unwrap();
        let b = put_object(&conn, &text).unwrap();
        assert_eq!(a, b);
        assert_eq!(get_object(&conn, &a).unwrap(), text);

        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "duplicate content must not create a second object");

        let (raw, stored) = object_store_bytes(&conn).unwrap();
        assert!(
            stored * 3 < raw,
            "repetitive text must compress at least 3x, got {} -> {}",
            raw,
            stored
        );
    }

    #[test]
    fn tiny_objects_are_stored_uncompressed_when_zlib_would_grow_them() {
        let conn = mem_db();
        let tiny = "a\n";
        let h = put_object(&conn, tiny).unwrap();
        assert_eq!(get_object(&conn, &h).unwrap(), tiny);

        let (flag, stored): (i64, i64) = conn
            .query_row(
                "SELECT compressed, LENGTH(content) FROM objects WHERE hash = ?1",
                params![h],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(flag, 0, "a 2-byte object must not be stored compressed");
        assert!(
            stored <= tiny.len() as i64 + 2,
            "stored size {} should not exceed the raw size {}",
            stored,
            tiny.len()
        );
    }

    #[test]
    fn missing_object_is_an_error_not_empty_string() {
        let conn = mem_db();
        let err = get_object(&conn, "deadbeef").unwrap_err().to_string();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn repo_state_upsert() {
        let conn = mem_db();
        set_state(&conn, "current_branch", "main").unwrap();
        assert_eq!(current_branch(&conn).unwrap(), "main");
        set_state(&conn, "current_branch", "dev").unwrap();
        assert_eq!(current_branch(&conn).unwrap(), "dev");
    }

    #[test]
    fn unknown_branch_is_an_error() {
        let conn = mem_db();
        assert!(reachable_from(&conn, "nope").is_err());
        assert!(branch_head(&conn, "nope").is_err());
    }

    #[test]
    fn ids_are_unique_across_calls() {
        let conn = mem_db();
        let a = new_changeset_id(&conn, "m", "a").unwrap();
        let b = new_changeset_id(&conn, "m", "a").unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 14, "cs + 12 hex");
    }

    fn add_cs(conn: &Connection, id: &str, p1: Option<&str>, p2: Option<&str>) {
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
             VALUES(?1,'m','a',1,'committed',?2,?3,'main')",
            params![id, p1, p2],
        )
        .unwrap();
    }

    #[test]
    fn reachability_follows_both_parents_of_a_merge() {
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        add_cs(&conn, "cs3", Some("cs1"), None);
        add_cs(&conn, "cs4", Some("cs2"), Some("cs3"));
        conn.execute("UPDATE branches SET head='cs4' WHERE name='main'", [])
            .unwrap();

        let r = reachable_from(&conn, "main").unwrap();
        for id in ["cs1", "cs2", "cs3", "cs4"] {
            assert!(
                r.contains(&id.to_string()),
                "{} must stay reachable, got {:?}",
                id,
                r
            );
        }
    }

    #[test]
    fn merge_base_finds_the_fork_point() {
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        add_cs(&conn, "cs3", Some("cs2"), None);
        add_cs(&conn, "cs4", Some("cs2"), None);
        assert_eq!(
            merge_base(&conn, "cs3", "cs4").unwrap().as_deref(),
            Some("cs2")
        );
        assert_eq!(
            merge_base(&conn, "cs2", "cs3").unwrap().as_deref(),
            Some("cs2")
        );
    }

    #[test]
    fn merge_base_returns_every_best_candidate_of_a_criss_cross() {
        // The shape: two branches each merge the other, twice. A and B both descend from base; A1 and
        // B1 merge each other's opposite, and then A2 and B2 merge those merges. There is no single
        // best common ancestor - A1 and B1 are both best, because neither reaches the other - and any
        // merge that picks one of them silently discards the other's changes.
        //
        //     base -> A1 --\        A2 --\
        //              \   M1 ---...  \    M2
        //               \  /            \  /
        //     base -> B1 --/        B2 --/
        //
        // git reports both and lets a recursive merge build a virtual base from them. Returning one
        // is what makes a criss-cross merge lose a change without reporting a conflict.
        // Both merges have to be reached by both sides, or it is not a criss-cross. The first
        // version of this fixture chained a2 -> m1a -> a1 and b2 -> m1b -> b1 separately, which left
        // m1a unreachable from b2; the two answers that came back, a1 and b1, were correct for that
        // graph. The shape only has two bases when each merge is an ancestor of both tips.
        let conn = mem_db();
        add_cs(&conn, "base", None, None);
        add_cs(&conn, "a1", Some("base"), None);
        add_cs(&conn, "b1", Some("base"), None);
        add_cs(&conn, "m1a", Some("a1"), Some("b1"));
        add_cs(&conn, "m1b", Some("b1"), Some("a1"));
        add_cs(&conn, "a2", Some("m1a"), Some("m1b"));
        add_cs(&conn, "b2", Some("m1b"), Some("m1a"));

        let bases = merge_bases(&conn, "a2", "b2").unwrap();
        let mut got: Vec<String> = bases;
        got.sort();
        assert_eq!(
            got,
            vec!["m1a".to_string(), "m1b".to_string()],
            "a criss-cross has two best common ancestors; returning fewer loses a change"
        );
    }

    /// Run `f` and return how many statements SQLite started while it ran.
    ///
    /// The count is the property that matters and a clock is not: `walk_ancestors` takes a
    /// `&ParentMap`, not a `&Connection`, so the walk cannot read a row even if someone tried. What
    /// a later change can do is put the read back around the loop, and that shows up as a count
    /// that grows with the history rather than a duration that may or may not be separable from
    /// scheduling noise.
    ///
    /// `SQLITE_TRACE_STMT` fires when a prepared statement begins running. `parent_map` prepares one
    /// statement and reads all rows from it, so a walk over a map costs one, no matter how many rows
    /// the map has.
    fn statements_during(conn: &mut Connection, f: impl FnOnce(&Connection)) -> usize {
        // One implementation, on `super`. This module used to keep its own copy with its own
        // process-wide counter and the same wrong comment about tests running one at a time; two
        // copies meant two places to fix a race and they did in fact drift.
        super::statements_during_for_test(conn, f)
    }

    #[test]
    fn two_threads_counting_statements_do_not_see_each_others_work() {
        // The defect this guards, and why it is a test rather than a note: the counter used to be a
        // process-wide `static AtomicUsize`, so two tests counting at the same time shared it. On a
        // release run one suite reported both count tests failing together while eleven local runs
        // in a row passed, which is what a race looks like from the outside.
        //
        // Two threads, each running a known number of statements. With a shared counter each thread
        // reads the other's statements and the two numbers are wrong; with a per-thread counter each
        // reads its own. No timing is involved, so the test is not a flake waiting to be rerun.
        let one = std::thread::spawn(|| {
            let mut conn = Connection::open_in_memory().unwrap();
            super::statements_during_for_test(&mut conn, |c| {
                c.execute("CREATE TABLE a(x)", []).unwrap();
            })
        });
        let many = std::thread::spawn(|| {
            let mut conn = Connection::open_in_memory().unwrap();
            super::statements_during_for_test(&mut conn, |c| {
                c.execute("CREATE TABLE b(x)", []).unwrap();
                for i in 0..20 {
                    c.execute("INSERT INTO b(x) VALUES(?1)", [i]).unwrap();
                }
            })
        });
        let one = one.join().unwrap();
        let many = many.join().unwrap();
        // Each closure runs exactly one statement more than the number it issues itself, because
        // `CREATE TABLE` is one and every `INSERT` is one. What matters is that neither number is
        // inflated by the other thread: `one` must stay at 1, and `many` at 21, whatever order the
        // two threads ran in.
        assert_eq!(
            one, 1,
            "the one-statement thread counted {one}: it is reading another thread's statements"
        );
        assert_eq!(
            many, 21,
            "the twenty-one-statement thread counted {many}: the counter is not per thread"
        );
    }

    #[test]
    fn answering_a_merge_base_reads_the_parent_table_once_whatever_the_history_length() {
        // The defect this guards: `merge_bases` used to call `ancestors` once per input and then once
        // per common ancestor, and `ancestors` read the parent row of every changeset it visited.
        // On a linear history of n that is n queries plus n more per candidate. It passed every
        // correctness test in this file, because the answer was right; only the number of reads was
        // wrong, and nothing counted them.
        //
        // Two histories of very different lengths, the same question asked of each: forked, so the
        // answer is a real merge base and not the fast-forward the generations settle in one query.
        // A count that grows with the second history is the N+1 shape coming back.
        fn count_for(n: usize) -> usize {
            let mut conn = mem_db();
            // A line, then a fork at the tip and a re-merge: `merge_bases` is reached by the two
            // branch heads, and neither contains the other, so the generation shortcut declines.
            for i in 0..n {
                let id = format!("c{i}");
                let parent = if i == 0 {
                    None
                } else {
                    Some(format!("c{}", i - 1))
                };
                add_cs(&conn, &id, parent.as_deref(), None);
            }
            add_cs(&conn, "left", Some(&format!("c{}", n - 1)), None);
            add_cs(&conn, "right", Some(&format!("c{}", n - 1)), None);
            statements_during(&mut conn, |c| {
                let _ = merge_bases(c, "left", "right");
            })
        }

        let small = count_for(8);
        let large = count_for(400);

        assert_eq!(
            small, large,
            "reading the parent table must not be repeated per changeset: {small} statements over a \
             short history, {large} over one fifty times longer"
        );
        // One read of the parent map, plus the two generation lookups the shortcut tries first.
        // Stated as a ceiling rather than an equality so a change that removes a lookup passes, and
        // one that adds a per-row read does not.
        assert!(
            large <= 5,
            "a merge base over 400 changesets took {large} statements; the parent table should be \
             read once"
        );
    }

    #[test]
    fn merge_bases_returns_one_for_an_ordinary_fork() {
        // The common case must not start returning two: one base is what a three-way merge needs, and
        // a list of one is the honest shape of that.
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        add_cs(&conn, "cs3", Some("cs1"), None);
        assert_eq!(
            merge_bases(&conn, "cs2", "cs3").unwrap(),
            vec!["cs1".to_string()]
        );
    }

    #[test]
    fn is_ancestor_answers_both_directions() {
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        add_cs(&conn, "cs3", Some("cs2"), None);

        assert!(
            is_ancestor(&conn, "cs1", "cs3").unwrap(),
            "root reaches the tip"
        );
        assert!(
            !is_ancestor(&conn, "cs3", "cs1").unwrap(),
            "the tip is not before the root"
        );
        assert!(
            is_ancestor(&conn, "cs3", "cs3").unwrap(),
            "a point is its own ancestor"
        );
    }

    #[test]
    fn is_ancestor_says_no_for_two_siblings() {
        // A sibling has a lower generation than nothing and is not on the other's chain. The
        // generation shortcut must not turn this into a false "yes".
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        add_cs(&conn, "cs3", Some("cs1"), None);
        assert!(!is_ancestor(&conn, "cs2", "cs3").unwrap());
        assert!(!is_ancestor(&conn, "cs3", "cs2").unwrap());
    }

    #[test]
    fn is_ancestor_follows_the_second_parent_of_a_merge() {
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        add_cs(&conn, "cs3", Some("cs1"), None);
        add_cs(&conn, "cs4", Some("cs2"), Some("cs3"));
        // cs3 is only reachable through the merge's second parent, which is the parent a
        // first-parent walk would miss.
        assert!(is_ancestor(&conn, "cs3", "cs4").unwrap());
    }

    #[test]
    fn a_null_generation_still_answers_correctly() {
        // A repository migrated before the column was filled has no numbers. The shortcut cannot
        // fire, so the answer has to come from the walk, and the walk has to still be right.
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        assert!(is_ancestor(&conn, "cs1", "cs2").unwrap());
        assert!(!is_ancestor(&conn, "cs2", "cs1").unwrap());
    }

    #[test]
    fn merge_bases_of_a_fast_forward_is_the_older_point() {
        // One side already contains the other. The answer is the ancestor itself, and it has to be
        // reached without building the reachability map of every common ancestor.
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", Some("cs1"), None);
        add_cs(&conn, "cs3", Some("cs2"), None);
        conn.execute("UPDATE changesets SET generation = 1 WHERE id = 'cs1'", [])
            .unwrap();
        conn.execute("UPDATE changesets SET generation = 2 WHERE id = 'cs2'", [])
            .unwrap();
        conn.execute("UPDATE changesets SET generation = 3 WHERE id = 'cs3'", [])
            .unwrap();
        assert_eq!(
            merge_bases(&conn, "cs1", "cs3").unwrap(),
            vec!["cs1".to_string()]
        );
        assert_eq!(
            merge_bases(&conn, "cs3", "cs1").unwrap(),
            vec!["cs1".to_string()]
        );
    }

    #[test]
    fn merge_bases_of_unrelated_history_is_empty() {
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", None, None);
        assert!(merge_bases(&conn, "cs1", "cs2").unwrap().is_empty());
    }

    #[test]
    fn merge_base_of_unrelated_history_is_none() {
        let conn = mem_db();
        add_cs(&conn, "cs1", None, None);
        add_cs(&conn, "cs2", None, None);
        assert_eq!(merge_base(&conn, "cs1", "cs2").unwrap(), None);
    }

    #[test]
    fn latest_hash_follows_reachability_not_globally_newest() {
        let conn = mem_db();
        let h1 = put_object(&conn, "v1\n").unwrap();
        let h2 = put_object(&conn, "v2\n").unwrap();

        for (id, parent, hash, ver) in [("cs1", None, &h1, 1i64), ("cs2", Some("cs1"), &h2, 2)] {
            conn.execute(
                "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
                 VALUES(?1, 'm', 'a', 1, 'committed', ?2, 'main')",
                params![id, parent],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
                 VALUES('f.txt', ?1, ?2, ?3, 1)",
                params![ver, hash, id],
            )
            .unwrap();
            // hash_at_point reads changeset_files, so a fixture that only wrote
            // file_versions would not describe a real repository.
            conn.execute(
                "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
                 VALUES(?1, 'f.txt', NULL, ?2)",
                params![id, hash],
            )
            .unwrap();
        }

        conn.execute("UPDATE branches SET head='cs2' WHERE name='main'", [])
            .unwrap();
        assert_eq!(
            latest_hash(&conn, "f.txt", "main").unwrap().as_deref(),
            Some(h2.as_str())
        );

        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('pinned', 'cs1', 0, 'main')",
            [],
        )
        .unwrap();
        assert_eq!(
            latest_hash(&conn, "f.txt", "pinned").unwrap().as_deref(),
            Some(h1.as_str())
        );
        assert_eq!(latest_hash(&conn, "absent.txt", "main").unwrap(), None);
    }

    #[test]
    fn a_busy_error_is_recognised() {
        // Shaped like the error SQLite raises when another process holds the
        // write lock. Recognising it is what lets the retry loop help.
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(5), // SQLITE_BUSY
            Some("database is locked".to_string()),
        );
        assert!(is_busy(&busy));

        let other = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(1), // SQLITE_ERROR
            Some("no such table".to_string()),
        );
        assert!(!is_busy(&other));

        assert!(!is_busy(&rusqlite::Error::QueryReturnedNoRows));
    }

    #[test]
    fn with_retry_passes_a_success_through() {
        let mut calls = 0;
        let v = with_retry(|| {
            calls += 1;
            Ok(7)
        })
        .unwrap();
        assert_eq!(v, 7);
        assert_eq!(calls, 1);
    }

    #[test]
    fn with_retry_gives_up_on_an_error_that_is_not_busy() {
        let mut calls = 0;
        let r: ZResult<()> = with_retry(|| {
            calls += 1;
            Err(bad("no such column".to_string()))
        });
        assert!(r.is_err());
        assert_eq!(calls, 1, "a non-busy error must not be retried");
    }

    #[test]
    fn with_retry_retries_a_busy_error_then_succeeds() {
        let mut calls = 0;
        let v = with_retry(|| {
            calls += 1;
            if calls < 4 {
                Err(Box::new(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(5),
                    Some("database is locked".to_string()),
                ))
                    as Box<dyn std::error::Error + Send + Sync>)
            } else {
                Ok(calls)
            }
        })
        .unwrap();
        assert_eq!(v, 4);
        assert_eq!(calls, 4);
    }

    #[test]
    fn resolve_rev_accepts_a_branch_name() {
        // `show main:file.txt` passes "main". A resolver that only knew
        // changeset ids answered "file does not exist" for a file that was in
        // the head tree, which is how this was found.
        let conn = mem_db();
        let h = put_object(&conn, "x\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
             VALUES('cs1', 'm', 'a', 1, 'committed', NULL, 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('cs1', 'x.txt', NULL, ?1)",
            params![h],
        )
        .unwrap();
        conn.execute("UPDATE branches SET head='cs1' WHERE name='main'", [])
            .unwrap();

        assert_eq!(resolve_rev(&conn, "main").unwrap().as_deref(), Some("cs1"));
    }

    #[test]
    fn resolve_rev_accepts_a_changeset_id_and_a_tag() {
        let conn = mem_db();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
             VALUES('cs9', 'm', 'a', 1, 'committed', NULL, 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tags(name, changeset_id, created_at) VALUES('v1', 'cs9', 1)",
            [],
        )
        .unwrap();

        assert_eq!(resolve_rev(&conn, "cs9").unwrap().as_deref(), Some("cs9"));
        assert_eq!(resolve_rev(&conn, "v1").unwrap().as_deref(), Some("cs9"));
    }

    #[test]
    fn resolve_rev_reports_an_unknown_name() {
        let conn = mem_db();
        assert_eq!(resolve_rev(&conn, "nowhere").unwrap(), None);
    }

    #[test]
    fn resolve_rev_does_not_interpret_prefixes_as_like_patterns() {
        let conn = mem_db();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, branch)
             VALUES('csabcd1234', 'm', 'a', 1, 'committed', 'main')",
            [],
        )
        .unwrap();
        for rev in ["csab_d", "csab%4", "csab!d"] {
            assert_eq!(resolve_rev(&conn, rev).unwrap(), None, "{rev}");
        }
    }

    #[test]
    fn resolve_rev_accepts_literal_pattern_characters_in_prefixes() {
        let conn = mem_db();
        for id in ["cs!_%abc", "cs!XYZabc"] {
            conn.execute(
                "INSERT INTO changesets(id, message, author, created_at, status, branch)
                 VALUES(?1, 'm', 'a', 1, 'committed', 'main')",
                params![id],
            )
            .unwrap();
        }
        for rev in ["cs!_", "cs!_%", "cs!_%a"] {
            assert_eq!(
                resolve_rev(&conn, rev).unwrap().as_deref(),
                Some("cs!_%abc"),
                "{rev}"
            );
        }
    }

    #[test]
    fn resolve_rev_preserves_plain_prefixes_and_real_ambiguity() {
        let conn = mem_db();
        for (id, commit) in [
            ("csAbÉcd123", "abcdef0123456789"),
            ("csdupe123", "fedcba9876543210"),
            ("csdupe456", "0123456789abcdef"),
        ] {
            conn.execute(
                "INSERT INTO changesets(id, message, author, created_at, status, branch, git_commit)
                 VALUES(?1, 'm', 'a', 1, 'committed', 'main', ?2)",
                params![id, commit],
            )
            .unwrap();
        }
        assert_eq!(
            resolve_rev(&conn, "csaBÉ").unwrap().as_deref(),
            Some("csAbÉcd123")
        );
        assert_eq!(
            resolve_rev(&conn, "abcdef0").unwrap().as_deref(),
            Some("csAbÉcd123")
        );
        let error = resolve_rev(&conn, "csdupe").expect_err("two literal prefixes are ambiguous");
        assert!(
            error.to_string().contains("matches 2 changesets"),
            "{error}"
        );
    }

    #[test]
    fn placeholders_are_question_marks_only() {
        assert_eq!(in_placeholders(1), "?");
        assert_eq!(in_placeholders(3), "?,?,?");
        // No value can be hidden in this string, which is the point: it is the
        // only place SQL is assembled.
        assert!(!in_placeholders(5).contains('\''));
        assert!(!in_placeholders(5).contains("--"));
        assert!(!in_placeholders(5).contains(';'));
    }

    #[test]
    fn an_empty_list_matches_nothing_rather_than_failing() {
        // `IN ()` is a syntax error in SQLite, so an empty reachable set has to
        // become NULL and match nothing.
        assert_eq!(in_placeholders(0), "NULL");
    }

    #[test]
    fn a_query_built_with_the_helper_runs() {
        let conn = mem_db();
        let h = put_object(&conn, "x\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs1','m','a',1,'committed',NULL,'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','p.txt',NULL,?1)",
            params![h],
        )
        .unwrap();

        let ids = ["cs1".to_string()];
        let sql = format!(
            "SELECT COUNT(*) FROM changeset_files WHERE changeset_id IN ({})",
            in_placeholders(ids.len())
        );
        let n: i64 = conn.query_row(&sql, params![ids[0]], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_delta_whose_base_is_itself_a_delta_still_reads_back() {
        // The first edit stores a delta against v0. The second edit stores a
        // delta against the first delta. Reading the second must follow the
        // chain: reading the base's row directly returns an empty body, and the
        // rebuild then fails or produces the wrong bytes. This is regression
        // number one for the delta layer.
        let conn = mem_db();
        let v0: String = (0..200).map(|i| format!("line {}\n", i)).collect();
        let h0 = put_object(&conn, &v0).unwrap();

        let mut lines: Vec<String> = v0.lines().map(|s| s.to_string()).collect();
        lines[100] = "changed once".to_string();
        let v1 = lines.join("\n") + "\n";
        let h1 = put_object_against(&conn, &v1, Some(&h0)).unwrap();

        lines[100] = "changed twice".to_string();
        let v2 = lines.join("\n") + "\n";
        let h2 = put_object_against(&conn, &v2, Some(&h1)).unwrap();

        assert_eq!(get_object(&conn, &h1).unwrap(), v1, "first delta");
        assert_eq!(get_object(&conn, &h2).unwrap(), v2, "nested delta");
        assert_eq!(get_object(&conn, &h0).unwrap(), v0, "base still whole");
    }

    #[test]
    fn delta_depth_propagates_query_errors() {
        let conn = mem_db();
        assert_eq!(delta_depth(&conn, "missing").unwrap(), 0);
        conn.execute_batch("DROP TABLE deltas").unwrap();
        let error = delta_depth(&conn, "missing")
            .expect_err("a failed depth query must not look like a whole object");
        assert!(error.to_string().contains("deltas"), "{error}");
    }

    #[test]
    fn delta_depth_counts_the_whole_chain_in_one_query() {
        // The count is what decides whether an object may be a base, so it has to be right at the
        // ends: a whole object is depth 0, a chain of three is 3, and the cap stops a cycle
        // instead of looping. This replaced a loop that asked the database once per link; the
        // answer has to be identical, because the guard that keeps chains shallow reads it.
        let conn = mem_db();
        let v0: String = (0..200).map(|i| format!("line {}\n", i)).collect();
        let h0 = put_object(&conn, &v0).unwrap();
        assert_eq!(
            delta_depth(&conn, &h0).unwrap(),
            0,
            "a whole object has no chain"
        );

        let mut lines: Vec<String> = v0.lines().map(|s| s.to_string()).collect();
        let mut prev = h0;
        for round in 1..=3 {
            lines[10] = format!("round {}\n", round);
            let body = lines.join("\n") + "\n";
            prev = put_object_against(&conn, &body, Some(&prev)).unwrap();
            assert_eq!(
                delta_depth(&conn, &prev).unwrap(),
                round,
                "chain length after {} edits",
                round
            );
        }
    }

    #[test]
    fn a_cycle_in_the_delta_table_does_not_loop_forever() {
        // A store this program never writes can still be handed to it: a cycle in `deltas` would
        // make an uncapped walk run for ever. The cap has to be inside the query, not around it.
        let conn = mem_db();
        conn.execute(
            "INSERT INTO deltas(hash, base, payload, created_at) VALUES('a', 'b', x'', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deltas(hash, base, payload, created_at) VALUES('b', 'a', x'', 1)",
            [],
        )
        .unwrap();
        let d = delta_depth(&conn, "a").unwrap();
        assert!(
            d <= MAX_DELTA_DEPTH + 1,
            "a cycle must stop at the cap, got {}",
            d
        );
    }

    #[test]
    fn thirty_successive_edits_all_read_back() {
        // The bench that found the nested-delta defect drove thirty edits. Each
        // one has to read back exactly, not just the last.
        let conn = mem_db();
        let mut lines: Vec<String> = (0..300).map(|i| format!("line {}\n", i)).collect();
        let mut contents = vec![lines.join("")];
        let mut hashes = vec![put_object(&conn, &contents[0]).unwrap()];

        for round in 1..=30 {
            lines[150] = format!("edited round {}\n", round);
            let text = lines.join("");
            let prev = hashes.last().unwrap().clone();
            let h = put_object_against(&conn, &text, Some(&prev)).unwrap();
            contents.push(text);
            hashes.push(h);
        }

        for (i, h) in hashes.iter().enumerate() {
            assert_eq!(
                get_object(&conn, h).unwrap(),
                contents[i],
                "version {} did not read back",
                i
            );
        }
    }

    #[test]
    fn a_corrupt_delta_is_an_error_not_wrong_content() {
        let conn = mem_db();
        let v0: String = (0..100).map(|i| format!("l{}\n", i)).collect();
        let h0 = put_object(&conn, &v0).unwrap();
        let mut lines: Vec<String> = v0.lines().map(|s| s.to_string()).collect();
        lines[50] = "changed".to_string();
        let v1 = lines.join("\n") + "\n";
        let h1 = put_object_against(&conn, &v1, Some(&h0)).unwrap();

        // Corrupt the payload in place.
        conn.execute(
            "UPDATE deltas SET payload = X'00' WHERE hash = ?1",
            params![h1],
        )
        .unwrap();
        assert!(
            get_object(&conn, &h1).is_err(),
            "corruption must not be silent"
        );
    }

    #[test]
    fn a_long_edit_history_keeps_the_delta_chain_shallow() {
        // Without a cap the chain grows by one link per edit, so reading the
        // newest version costs a decompression per edit that came before it. A
        // 200 line file with 120 versions took 131 ms to commit and the chain was
        // 120 links deep. The cap restarts the chain periodically, and this test
        // pins both the depth and the fact that every version still reads back.
        let conn = mem_db();
        let mut lines: Vec<String> = (0..200).map(|i| format!("line {}\n", i)).collect();
        let mut contents = vec![lines.join("")];
        let mut hashes = vec![put_object(&conn, &contents[0]).unwrap()];

        for round in 1..=60 {
            lines[50] = format!("edited round {}\n", round);
            let text = lines.join("");
            let prev = hashes.last().unwrap().clone();
            let h = put_object_against(&conn, &text, Some(&prev)).unwrap();
            contents.push(text);
            hashes.push(h);
        }

        let depth = delta_depth(&conn, hashes.last().unwrap()).unwrap();
        assert!(
            depth <= MAX_DELTA_DEPTH,
            "chain depth {} exceeds the cap {}",
            depth,
            MAX_DELTA_DEPTH
        );

        for (i, h) in hashes.iter().enumerate() {
            assert_eq!(
                get_object(&conn, h).unwrap(),
                contents[i],
                "version {} broke",
                i
            );
        }
    }
    #[test]
    fn a_sidecar_object_whose_file_is_gone_is_an_error_not_an_empty_object() {
        // #95: a sidecar object's row holds `content = x''`, `compressed = 0`, `sidecar = 1`. When
        // the file was missing, `sidecar::read` returned `None` and the read fell through to the row,
        // which answered "empty object". A grouped object whose group is missing already fails
        // closed, because `decompress_bytes(x'')` errors; this is the same case.
        let d = std::env::temp_dir().join(format!("gesta-sidecar-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();

        // Above `sidecar::INLINE_LIMIT` (4 MiB), or it stays inline and this tests nothing.
        let body: Vec<u8> = (0..(crate::store::sidecar::INLINE_LIMIT + 1024))
            .map(|i| (i % 251) as u8)
            .collect();
        let hash = put_object_bytes(&conn, &body).unwrap();
        // The object reads correctly while its file exists.
        assert_eq!(get_object_bytes(&conn, &hash).unwrap(), body);

        // Remove the sidecar file. The row stays, still saying where the body is.
        let file = crate::store::sidecar::path_for(&d, &hash).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(!file.exists());

        match get_object_bytes(&conn, &hash) {
            Ok(bytes) => panic!(
                "a missing sidecar must not read as {} byte(s) of content",
                bytes.len()
            ),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("sidecar"),
                    "the error must say what is missing, got: {msg}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn a_head_move_that_cannot_rebuild_the_tree_is_rolled_back() {
        // #96: the head UPDATE and the tree rebuild were separate statements, so a failure between
        // them left `branch_tree` drifted from `head` - the head on a commit whose files are not in
        // the tree. `status` then reports committed files as new, and `fsck` does not catch it
        // because it never compares the two. The measurement: make the tree rebuild fail, then
        // assert the head did not move.
        //
        // The obstacle is a trigger on `branch_tree`, a data-level failure; a permission trick would
        // not work because the container runs as root.
        let conn = mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-head-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        crate::repo::tests::commit_files(&conn, "cs1", "cs1", &[("a.txt", "one\n")]);
        set_branch_head(&conn, "main", "cs1").unwrap();
        crate::repo::tests::commit_files(&conn, "cs2", "cs2", &[("b.txt", "two\n")]);
        // `commit_files` moves the head itself, so put it back: the point of this test is the move
        // from cs1 to cs2, not the commits.
        conn.execute("UPDATE branches SET head = 'cs1' WHERE name = 'main'", [])
            .unwrap();

        let head_before: String = conn
            .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            head_before, "cs1",
            "the fixture must start from a known head"
        );

        conn.execute_batch(
            "CREATE TRIGGER refuse_tree BEFORE INSERT ON branch_tree
             BEGIN SELECT RAISE(ABORT, 'the tree refuses'); END;",
        )
        .unwrap();

        let err = set_branch_head(&conn, "main", "cs2").unwrap_err();
        assert!(
            err.to_string().contains("the tree refuses"),
            "the trigger must be the reason, not something else: {err}"
        );

        let head_after: String = conn
            .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            head_after, head_before,
            "a head move whose tree rebuild failed must be undone; head is {head_after}, was \
             {head_before}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn reading_through_a_delta_cycle_reports_corruption_instead_of_dying() {
        // #94: the recursive CTE caps each query at MAX_DELTA_DEPTH links, but a longer chain is
        // finished by calling `get_object` on the far end - and that call had no depth counter. A
        // cycle in `deltas` then recursed until the stack overflowed and killed the process. The
        // existing test covers `delta_depth` only, which is why this survived.
        //
        // Run on a big-stack thread so that a regression shows up as a failure here rather than as
        // the whole test binary aborting with no message: a stack overflow cannot be caught, so the
        // only way to report it is to give it room and let the depth counter be what stops it.
        let handle = std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let conn = mem_db();
                for (h, b) in [("a", "b"), ("b", "a")] {
                    conn.execute(
                        "INSERT INTO deltas(hash, base, payload, created_at) VALUES(?1, ?2, x'', 1)",
                        rusqlite::params![h, b],
                    )
                    .unwrap();
                }
                // `ZResult` holds a non-Send error, so the thread hands back a plain String.
                match get_object(&conn, "a") {
                    Ok(text) => Err(format!("a two-link cycle has no base, yet the read returned: {text:?}")),
                    Err(e) => Ok(e.to_string()),
                }
            })
            .unwrap();
        let out = handle.join().expect("the read must not kill the thread");
        match out {
            Ok(msg) => assert!(
                msg.contains("cycle") || msg.contains("does not terminate"),
                "the error must name the cycle, got: {msg}"
            ),
            Err(bad) => panic!("{bad}"),
        }
    }
    #[test]
    fn a_bomb_is_refused_instead_of_allocated() {
        // #101, #156: `read_to_end` grows until the decoder says it is done, so a small compressed
        // body claiming gigabytes is allocated in full before anyone looks at it. This is not
        // hypothetical: zlib reaches about 1032:1, and the pack reader and the bundle decoder both
        // take input from other people.
        //
        // The fixture is a real bomb at a small ceiling rather than a gigabyte of zeros, so the test
        // runs in milliseconds. What is being checked is the arithmetic and the refusal, not zlib.
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(&vec![0u8; 8 * 1024 * 1024]).unwrap();
        let bomb = enc.finish().unwrap();
        assert!(
            bomb.len() < 64 * 1024,
            "the fixture must be small, or it is not a bomb: {} bytes",
            bomb.len()
        );

        let err = match inflate_capped(ZlibDecoder::new(&bomb[..]), 1024 * 1024) {
            Ok(v) => panic!(
                "a {}-byte body inflated to {} bytes past a 1 MiB ceiling without complaint",
                bomb.len(),
                v.len()
            ),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("decompression bomb") || err.contains("inflates past"),
            "the refusal must say what it thinks happened, got: {err}"
        );

        // And a body under the ceiling still inflates, or the cap would just be a bug.
        let small = compress_bytes(b"under the ceiling").unwrap();
        assert_eq!(
            decompress_bytes(&small).unwrap(),
            b"under the ceiling".to_vec()
        );
    }
    #[test]
    fn gc_leaves_no_orphan_delta_row_and_the_content_stays_readable() {
        // #276: gc deleted the `objects` row and kept the `deltas` row. `get_object_at_depth` treats a
        // `deltas` row as decisive, so when the same content was stored again later - whole, because
        // its base had been collected - every read found the stale delta first and failed the hash
        // check. The bytes were fine; the leftover row made them unreadable.
        let conn = mem_db();
        let base: String = (0..300).map(|n| format!("line {n:06}\n")).collect();
        let tip = format!("{base}one extra line\n");

        let h_base = put_object(&conn, &base).unwrap();
        let h_tip = put_object_against(&conn, &tip, Some(&h_base)).unwrap();
        assert!(
            delta_depth(&conn, &h_tip).unwrap() >= 1,
            "the fixture must store the tip as a delta, or there is nothing to orphan"
        );

        // Nothing references either object, so gc collects both.
        let deleted = gc(&conn).unwrap();
        assert!(deleted >= 2, "both objects were unreachable, got {deleted}");

        let orphan: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM deltas WHERE hash = ?1",
                params![&h_tip],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            orphan, 0,
            "gc deleted the object but left its deltas row, which makes the content unreadable later"
        );

        // The content comes back, stored whole this time because its base is gone.
        let again = put_object(&conn, &tip).unwrap();
        assert_eq!(again, h_tip, "the same bytes hash to the same name");
        let read = get_object(&conn, &again)
            .expect("content stored after a gc must be readable, not shadowed by a stale delta");
        assert_eq!(read, tip);
    }
    #[test]
    fn adding_a_column_clears_the_column_cache_it_just_invalidated() {
        // #308: `invalidate_columns` declared its own `thread_local` of a different type, so its
        // `remove` hit a map nobody wrote and the real cache kept the stale list. `ensure_column`
        // then saw the column as missing, ran the `ALTER` again, and swallowed "duplicate column"
        // as success - which hid the fact that the cache was never cleared.
        //
        // A stale entry is visible from the outside as work repeated: the second `ensure_column`
        // returns false (the column already existed) but only if the cache was refreshed. If it
        // returns true the cache lied, because it re-added a column that was already there.
        let conn = mem_db();
        conn.execute_batch("CREATE TABLE t_fresh (a TEXT)").unwrap();

        assert!(
            ensure_column(&conn, "t_fresh", "b", "TEXT").unwrap(),
            "the first call adds the column"
        );
        assert!(
            !ensure_column(&conn, "t_fresh", "b", "TEXT").unwrap(),
            "the second call must see the column the first one added, which means the cache was \
             cleared; returning true here means it re-ran the ALTER against a stale list"
        );

        // And what the cache answers now must match the table.
        let cached = columns_cached(&conn, "t_fresh").unwrap();
        assert!(cached.contains(&"b".to_string()), "cached list: {cached:?}");
    }

    #[test]
    fn clearing_a_branch_head_leaves_no_tree_behind() {
        // #309: the two statements ran with no savepoint. A crash between them left `head` NULL with
        // the old tree in place, and the next commit applied onto that stale tree - resurrecting
        // files the tree had lost.
        let conn = mem_db();
        // `mem_db` already carries a `main` branch from `init_schema`.
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        // Build the tree the way a commit does: one path, one object, one branch_tree row.
        let hash = put_object(&conn, "a\n").unwrap();
        conn.execute(
            "INSERT INTO branch_tree(branch, path, hash) VALUES('main', 'a.txt', ?1)",
            params![hash],
        )
        .unwrap();
        let before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM branch_tree WHERE branch = 'main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(before, 1, "the tree starts with one path");

        clear_branch_head(&conn, "main").unwrap();

        let head: Option<String> = conn
            .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(head.is_none(), "the head is cleared");
        let after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM branch_tree WHERE branch = 'main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            after, 0,
            "and the tree goes with it, not one without the other"
        );
    }
    #[test]
    fn both_readers_agree_that_a_missing_sidecar_is_corruption() {
        // #277: `get_object_bytes` was fixed under #95 to fail closed on a missing sidecar, but
        // `read_whole` still selected only `content, compressed`. It never saw the `sidecar` column,
        // so the row's empty body came back as `Ok("")` - the object read as an empty file while the
        // bytes reader called the store damaged. Two readers, one object, two answers.
        //
        // Both readers are asserted here, in one test, because the defect is the disagreement. A
        // future edit that fixes only one of them fails on the other side.
        let d = std::env::temp_dir().join(format!("gesta-sidecar-agree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();

        // Above `sidecar::INLINE_LIMIT` (4 MiB), or the body stays inline and this tests nothing.
        let body: Vec<u8> = (0..(crate::store::sidecar::INLINE_LIMIT + 1024))
            .map(|i| (i % 251) as u8)
            .collect();
        let hash = put_object_bytes(&conn, &body).unwrap();
        assert!(
            object_is_sidecar(&conn, &hash),
            "the fixture must be a sidecar object"
        );

        // Remove the file the row points at. The row stays, still claiming the body lives there.
        let file = crate::store::sidecar::path_for(&d, &hash).unwrap();
        std::fs::remove_file(&file).unwrap();

        let bytes_err = match get_object_bytes(&conn, &hash) {
            Ok(b) => panic!(
                "bytes reader returned {} byte(s) for a lost object",
                b.len()
            ),
            Err(e) => e.to_string(),
        };
        let text_err = match read_whole(&conn, &hash) {
            // The empty string is the answer this test exists to prevent: it is what made `show`
            // read a missing 4 MiB object as an empty file.
            Ok(t) => panic!(
                "text reader returned {:?} for a lost object instead of reporting corruption",
                t
            ),
            Err(e) => e.to_string(),
        };
        assert!(
            bytes_err.contains("sidecar") && text_err.contains("sidecar"),
            "both readers must name the sidecar, got bytes={bytes_err:?} text={text_err:?}"
        );

        let _ = std::fs::remove_dir_all(&d);
    }
}
