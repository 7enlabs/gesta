//! The store tier.
//! SQLite storage: schema, compressed object store, refs, graph queries.

pub mod cache;
pub mod chunks;
pub mod content;
pub mod delta;
pub mod delta_pack;
/// The same view on Linux, with the driver that platform has.
#[cfg(target_os = "linux")]
pub mod fuse_mount;
// Only macOS calls into the NFS server, so every item here is dead code elsewhere; the tests still
// run on every platform, which is the point of keeping it unconditional.
pub mod gitobj;
pub mod gitpack;
pub mod liveset;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod nfs;
pub mod object_cache;
pub mod pack;
pub mod packfile;
pub mod sealed;
pub mod sidecar;
pub mod sparse;
// Compiled on every platform so its tests run everywhere, but only the two mount drivers use it:
// on a platform with neither, every item is dead and clippy is right to say so.
pub mod statpack;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub mod tree_overlay;
pub mod tree_value;
pub mod treeindex;
pub mod treepack;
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
/// Forgetting to bump does not corrupt anything, but a repository created by an older build keeps
/// paying the migration cost on every open - and, worse, a table added without the bump is never
/// created on those repositories at all, so the first query against it answers `no such table`.
/// That is what happened to `checkpoints` when it landed under a stale `8`.
const SCHEMA_VERSION: i64 = 19;

/// Environment variable holding the store passphrase. Empty or unset means a plaintext store.
pub const STORE_PASSPHRASE_ENV: &str = "GESTA_STORE_PASSPHRASE";

pub(crate) fn store_passphrase() -> Option<String> {
    std::env::var(STORE_PASSPHRASE_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn auth_error(msg: String) -> Box<dyn std::error::Error> {
    crate::support::error::Error::new(crate::support::error::Code::Auth, msg).into()
}

/// True when the file is missing, empty, or starts with SQLite's own header.
///
/// SQLCipher encrypts page one, so an encrypted store has no SQLite magic. That gives the open path
/// a way to say \"set the passphrase\" before handing a random-looking file to SQLite, which would
/// otherwise answer only `file is not a database`.
fn is_plaintext_db(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return true;
    };
    let mut header = [0u8; 16];
    match f.read_exact(&mut header) {
        Ok(()) => &header == b"SQLite format 3\0",
        Err(_) => true,
    }
}

/// The error every path uses when the store is locked and the passphrase is unset.
pub(crate) fn store_locked(what: String) -> Box<dyn std::error::Error> {
    auth_error(format!(
        "store {what} is encrypted: set {} to the store passphrase",
        STORE_PASSPHRASE_ENV
    ))
}

fn has_content(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
}

/// Install the key before any other statement, and prove it can read an existing file.
///
/// SQLCipher wants `PRAGMA key` as the first statement on a connection. A fresh keyed file has no
/// rows to read yet, and querying it would force a page size before `open_db` sets 512, so the check
/// query runs only when there is already content on disk.
fn apply_store_key(
    conn: &Connection,
    path: &Path,
    pass: Option<&str>,
    existed: bool,
) -> ZResult<()> {
    // SQLCipher logs a HMAC failure to stderr itself; the error returned below already names the
    // fix, and a wrong passphrase should not print a C trace in front of it.
    let _ = conn.execute_batch("PRAGMA cipher_log_level=NONE;");
    // A file that already starts with SQLite's header is plaintext whatever the environment says:
    // an exported `GESTA_STORE_PASSPHRASE` handed to a plaintext repository must not turn it into a
    // failed unlock. Only a keyed file needs a key, and only a file with no header needs the message.
    if existed && is_plaintext_db(path) {
        return Ok(());
    }
    let Some(pass) = pass else {
        if existed {
            return Err(auth_error(format!(
                "store {} is encrypted: set {} to the store passphrase",
                path.display(),
                STORE_PASSPHRASE_ENV
            )));
        }
        return Ok(());
    };
    conn.pragma_update(None, "key", pass).map_err(|e| {
        auth_error(format!(
            "cannot unlock store {}: wrong {} or not a gesta store ({e})",
            path.display(),
            STORE_PASSPHRASE_ENV
        ))
    })?;
    if existed {
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
        .map_err(|e| {
            auth_error(format!(
                "cannot unlock store {}: wrong {} or not a gesta store ({e})",
                path.display(),
                STORE_PASSPHRASE_ENV
            ))
        })?;
    }
    Ok(())
}

fn open_db_with_passphrase(root: &Path, pass: Option<&str>) -> ZResult<Connection> {
    let path = db_path(root);
    let existed = has_content(&path);
    let conn = Connection::open(&path)?;
    // A store is encrypted by `gesta store encrypt`, never by having the variable exported: creating
    // a repository with `GESTA_STORE_PASSPHRASE` set in the shell must not silently make it keyed,
    // or a later command without the variable cannot open it.
    let pass = if existed { pass } else { None };
    apply_store_key(&conn, &path, pass, existed)?;
    tighten_store(&path);
    let timeout = busy_timeout_ms();
    conn.execute_batch(
        // Before WAL: a page size chosen after the database has a journal is ignored. 512 is the
        // smallest SQLite offers and the cheapest for a store whose rows are small: thirty mostly
        // empty tables cost 120 KB at 4096 and 15 KB at 512. Existing databases keep their page size;
        // the pragma is a no-op on them.
        &format!(
            "PRAGMA page_size=512;
         PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout={timeout};"
        ),
    )?;
    Ok(conn)
}

/// Whether the store file on disk is SQLCipher-encrypted. A missing or empty store reads as plaintext.
pub fn store_is_encrypted(root: &Path) -> bool {
    let path = db_path(root);
    has_content(&path) && !is_plaintext_db(&path)
}

pub fn open_db(root: &Path) -> ZResult<Connection> {
    let pass = store_passphrase();
    open_db_with_passphrase(root, pass.as_deref())
}

/// Take the "anyone on this machine" bits off the store and its siblings.
///
/// A repository created under the usual umask is 0644, and that file holds every blob the repository
/// has ever committed plus the sealed rows the secret store keeps. Any other local account can read
/// it. Group-shared repositories are a real setup, so the group bit is left alone: what is removed is
/// the "other" bit, which only ever grants access to accounts the repository owner never chose.
///
/// Creation flags are not enough here. Existing repositories keep the mode an older build gave them,
/// and the `-wal`/`-shm` files are made by SQLite beside the database, so the open path is the one
/// place that reaches all three.
#[cfg(unix)]
fn tighten_store(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let drop_other = |p: &Path| {
        if let Ok(meta) = std::fs::metadata(p) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o007 != 0 {
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode & 0o770));
            }
        }
    };
    drop_other(path);
    for suffix in ["-wal", "-shm"] {
        let mut sibling = path.as_os_str().to_os_string();
        sibling.push(suffix);
        drop_other(Path::new(&sibling));
    }
    if let Some(dir) = path.parent() {
        drop_other(dir);
    }
}

#[cfg(not(unix))]
fn tighten_store(_path: &Path) {}

/// How long a write waits for the lock before SQLite reports the database as busy.
///
/// 30 s is long enough for the writes a server actually serialises and short enough that a client
/// blocked behind a wedged writer gets an answer rather than a hang. `GESTA_BUSY_TIMEOUT_MS` exists
/// so that answer can be tested without a 30 s sleep, and so an operator on slow storage can raise
/// it; values outside 100 ms - 10 min are clamped rather than refused, because a bad tuning knob
/// should not stop a repository from opening.
fn busy_timeout_ms() -> u64 {
    std::env::var("GESTA_BUSY_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(100, 600_000))
        .unwrap_or(30_000)
}

/// Copy the log back into the database and truncate it.
///
/// The close-time checkpoint does this on a normal exit, which is why most commands never call it. A
/// command that is about to be followed by a scan of the directory cannot wait for that: it wants the
/// bytes gone while it can still report that they are, and `TRUNCATE` sets the log to zero bytes
/// rather than merely dropping the reference.
pub fn checkpoint_now(conn: &Connection) -> ZResult<()> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
}

/// Rewrite the database, then make that rewrite the file on disk.
///
/// `VACUUM` copies the live pages into a new database, but in WAL mode the pages it replaces are still
/// in the log, and the log is what a scan of the directory reads. A `TRUNCATE` checkpoint after the
/// vacuum is the step that actually removes them, so the two are one operation here rather than two
/// statements a caller can forget to pair.
/// The page size a store is rewritten at once it has outgrown the small-page trade.
///
/// 512-byte pages keep thirty mostly empty tables at 15 KB instead of 120 KB, which is the right
/// shape for a repository just started. The trade turns over as rows arrive: the same 100,000-file
/// store is 55 MB at 512 and 46 MB at 4096, and one scan reads 12 ms less because eight times fewer
/// pages are fetched. Setting the pragma immediately before a `VACUUM` is how SQLite changes a page
/// size on an existing file, so the rewrite `gc` already performs is the moment for it.
const PAGE_SIZE_GROWN: i64 = 4096;

/// Below this much data the 512-byte pages are still the cheaper shape.
const GROWN_ABOVE_BYTES: i64 = 8 << 20;

/// Read the store's page size whether SQLite answers with an integer or SQLCipher answers with the
/// string it returns from `PRAGMA cipher_page_size`; codec-enabled connections use the text form.
pub fn page_size(conn: &Connection) -> ZResult<i64> {
    use rusqlite::types::Value;
    let value: Value = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    match value {
        Value::Integer(n) => Ok(n),
        Value::Text(text) => text
            .parse()
            .map_err(|_| bad(format!("store reported an invalid page size: {text:?}"))),
        other => Err(bad(format!(
            "store reported an invalid page size: {other:?}"
        ))),
    }
}

pub fn vacuum(conn: &Connection) -> ZResult<()> {
    let page_size: i64 = page_size(conn)?;
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let grow =
        page_size < PAGE_SIZE_GROWN && page_size.saturating_mul(page_count) > GROWN_ABOVE_BYTES;
    if grow {
        // A page size cannot be changed while the log is in WAL: the pragma is read but the vacuum
        // that would apply it stays at the old size. Leaving WAL for the length of the rewrite is
        // what makes the setting take, and the last statement puts the log back.
        conn.execute_batch("PRAGMA journal_mode=DELETE;")?;
        conn.execute_batch(&format!("PRAGMA page_size={PAGE_SIZE_GROWN};"))?;
    }
    conn.execute_batch("VACUUM;")?;
    if grow {
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    }
    checkpoint_now(conn)
}

/// A read-only connection to the same database, for a second thread.
///
/// `rusqlite::Connection` is not `Sync`, so a parallel read has to open its own. WAL is a mode where
/// readers and a writer do not block each other, so this is the one thing a multi-threaded reader can
/// do: the export measured 4,423 ms on four cores against 4,780 on one, which says the remaining time
/// is sequential store reads rather than compression, and the reads are what this changes.
///
/// `query_only` is set so a bug in a reader cannot turn into a write that then has to queue behind
/// the writer it is not supposed to touch. Nothing here creates or migrates a schema: it is already
/// on disk, and a reader that failed because a table was missing would be hiding a real problem
/// behind an open.
fn open_db_read_only_with_passphrase(root: &Path, pass: Option<&str>) -> ZResult<Connection> {
    let path = db_path(root);
    let existed = has_content(&path);
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&path, flags)?;
    apply_store_key(&conn, &path, pass, existed)?;
    conn.execute_batch("PRAGMA query_only=ON;")?;
    conn.execute_batch(&format!("PRAGMA busy_timeout={};", busy_timeout_ms()))?;
    Ok(conn)
}

pub fn open_db_read_only(root: &Path) -> ZResult<Connection> {
    let pass = store_passphrase();
    open_db_read_only_with_passphrase(root, pass.as_deref())
}

/// Open a database copy that belongs to the store's encryption domain: a backup staging file or a
/// backup being verified. The key comes from the environment exactly as it does for the live store.
pub(crate) fn open_store_file(path: &Path) -> ZResult<Connection> {
    let pass = store_passphrase();
    open_store_file_with_passphrase(path, pass.as_deref())
}

fn open_store_file_with_passphrase(path: &Path, pass: Option<&str>) -> ZResult<Connection> {
    let existed = has_content(path);
    let conn = Connection::open(path)?;
    // Same rule as `open_db_with_passphrase`: a new file is never keyed by the environment being
    // set, so a backup staged while another test or shell has the variable does not come out
    // encrypted beside a plaintext source (SQLCipher's backup API refuses mixed pairs).
    let pass = if existed { pass } else { None };
    apply_store_key(&conn, path, pass, existed)?;
    tighten_store(path);
    Ok(conn)
}

/// Encrypt or decrypt a store in place, keeping every row.
///
/// SQLCipher writes the converted image beside the current file, checks it with `quick_check`, then
/// swaps it in and removes the old copy. A failure leaves the original database untouched. SQLCipher's
/// own `sqlcipher_export` does the copy, so the result is a real SQLCipher file and not a wrapper this
/// code has to know how to read back.
///
/// `encrypt = true` converts a plaintext store to an encrypted one with `passphrase`;
/// `encrypt = false` converts an encrypted store back to a plaintext SQLite file. Returns whether the
/// file changed, so calling it twice is harmless. The store must not be open by another process
/// writing to it; the checkpoint and SQLite's own locks enforce that.
pub fn set_store_encryption(root: &Path, passphrase: &str, encrypt: bool) -> ZResult<bool> {
    if passphrase.is_empty() {
        return Err(bad("the store passphrase cannot be empty"));
    }
    let path = db_path(root);
    if !has_content(&path) {
        return Err(bad(format!(
            "store {} does not exist; run `gesta init` first",
            path.display()
        )));
    }
    let plaintext = is_plaintext_db(&path);
    if encrypt && !plaintext {
        // Prove the passphrase already opens this file instead of reporting success on a typo.
        open_store_file_with_passphrase(&path, Some(passphrase))?;
        return Ok(false);
    }
    if !encrypt && plaintext {
        return Ok(false);
    }

    let tmp = {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".cipher-{}.tmp", crate::support::scratch::nonce()));
        PathBuf::from(name)
    };
    let _ = std::fs::remove_file(&tmp);
    // Reserve the temp file with the source's permissions before SQLite writes a plaintext page to it.
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let reserved = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&path) {
                let mode = meta.permissions().mode() & 0o770;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
            }
        }
        drop(reserved);
    }
    let result = convert_image(&path, &tmp, passphrase, encrypt).and_then(|()| {
        let check = if encrypt {
            open_store_file_with_passphrase(&tmp, Some(passphrase))
        } else {
            open_store_file_with_passphrase(&tmp, None)
        }?;
        let verdict: String = check
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(|e| bad(format!("converted store failed quick_check: {e}")))?;
        drop(check);
        if verdict != "ok" {
            return Err(bad(format!(
                "converted store failed quick_check: {verdict}"
            )));
        }
        install_db_image(&path, &tmp)?;
        for base in [sidecar::dir(root), crate::store::chunks::dir(root)] {
            sealed::convert_dir(&base, passphrase, encrypt)?;
        }
        Ok(())
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| true)
}

fn convert_image(path: &Path, tmp: &Path, passphrase: &str, encrypt: bool) -> ZResult<()> {
    let conn = Connection::open(path)?;
    let source_pass = if encrypt { None } else { Some(passphrase) };
    apply_store_key(&conn, path, source_pass, true)?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    // No stale WAL may follow the new image into place.
    conn.execute_batch("PRAGMA journal_mode=DELETE;")?;
    let tmp_text = tmp
        .to_str()
        .ok_or_else(|| bad(format!("store path is not UTF-8: {}", tmp.display())))?;
    let key_sql = if encrypt {
        format!("'{}'", passphrase.replace('\'', "''"))
    } else {
        "''".to_string()
    };
    conn.execute_batch(&format!(
        "ATTACH DATABASE '{}' AS migrated KEY {key_sql};",
        tmp_text.replace('\'', "''")
    ))
    .map_err(|e| bad(format!("could not open conversion target: {e}")))?;
    conn.query_row("SELECT sqlcipher_export('migrated')", [], |_| Ok(()))
        .map_err(|e| bad(format!("could not copy store rows: {e}")))?;
    conn.execute_batch("DETACH DATABASE migrated;")
        .map_err(|e| bad(format!("could not finish store copy: {e}")))?;
    Ok(())
}

/// Put `tmp` in place of `path`, keeping the old file until the swap succeeds.
fn install_db_image(path: &Path, tmp: &Path) -> ZResult<()> {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
    let mut old = path.as_os_str().to_os_string();
    old.push(format!(
        ".before-cipher-{}",
        crate::support::scratch::nonce()
    ));
    let old = PathBuf::from(old);
    std::fs::rename(path, &old)?;
    if let Err(e) = std::fs::rename(tmp, path) {
        let _ = std::fs::rename(&old, path);
        return Err(bad(format!(
            "could not install converted store, original restored: {e}"
        )));
    }
    if let Err(e) = std::fs::remove_file(&old) {
        return Err(bad(format!(
            "converted store is installed, but the old copy at {} could not be removed: {e}",
            old.display()
        )));
    }
    tighten_store(path);
    Ok(())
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

/// The profile a repository is on, stored as a `repo_state` value.
///
/// One switch is the point: a large repository needs several settings at once (packing and vacuum
/// out of the foreground, no glob matching on the hot path, watcher optional), and asking an operator
/// to assemble them by hand is how half of them end up wrong.
pub const PROFILE_KEY: &str = "profile";
pub const PROFILE_DEFAULT: &str = "default";
pub const PROFILE_LARGE: &str = "large";

/// Is this store on the large-repository profile?
///
/// An unset or unknown value reads as the default: the profile only ever *adds* caution, so a
/// repository written by an older binary keeps behaving as it did instead of being refused.
pub fn profile_is_large(conn: &Connection) -> ZResult<bool> {
    Ok(get_state(conn, PROFILE_KEY)?.as_deref() == Some(PROFILE_LARGE))
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    /// An unset profile is the default, and so is a value this binary does not know: a store written
    /// by a newer binary still opens, it just does not claim the large behaviour.
    #[test]
    fn an_absent_or_unknown_profile_reads_as_default() {
        let conn = crate::store::tests::mem_db();
        assert!(!profile_is_large(&conn).unwrap());
        set_state(&conn, PROFILE_KEY, PROFILE_LARGE).unwrap();
        assert!(profile_is_large(&conn).unwrap());
        set_state(&conn, PROFILE_KEY, "some-future-profile").unwrap();
        assert!(!profile_is_large(&conn).unwrap());
        set_state(&conn, PROFILE_KEY, PROFILE_DEFAULT).unwrap();
        assert!(!profile_is_large(&conn).unwrap());
    }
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

// The ancestry graph as a packed side file, so an ancestry question does not decode every row.
pub mod graphpack;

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
    let variable_limit =
        conn.limit(rusqlite::limits::Limit::SQLITE_LIMIT_VARIABLE_NUMBER)? as usize;
    let chunk_size = variable_limit.saturating_sub(1).max(1);
    let mut best: Option<(i64, i64, Option<String>)> = None;
    for ids in reachable.chunks(chunk_size) {
        let sql = format!(
            "SELECT cs.created_at, cs.rowid, cf.new_hash FROM changeset_files cf
             JOIN changesets cs ON cs.id = cf.changeset_id
             WHERE cf.path = ? AND cf.changeset_id IN ({})
             ORDER BY cs.created_at DESC, cs.rowid DESC LIMIT 1",
            in_placeholders(ids.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(ids.len() + 1);
        params.push(&path);
        params.extend(ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        let found: Option<(i64, i64, Option<String>)> = stmt
            .query_row(params.as_slice(), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        if let Some(found) = found {
            if best
                .as_ref()
                .is_none_or(|(created_at, rowid, _)| (found.0, found.1) > (*created_at, *rowid))
            {
                best = Some(found);
            }
        }
    }
    // A row with a NULL new_hash means the path was deleted at that point, and returning None is
    // exactly right for that case. The ordering across chunks keeps this identical to the old query.
    Ok(best.and_then(|(_, _, hash)| hash))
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
mod object_ids;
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
pub(crate) mod tests;
pub mod watch;
