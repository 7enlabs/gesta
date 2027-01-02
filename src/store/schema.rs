//! Schema creation and migration: the table definitions, the column cache, and the ALTERs.
//!
//! Split out of `store/mod.rs` (#379). This is the part that runs once, at open time, and decides
//! what shape the database has; everything else in the store tier assumes that answer.
//!
//! The column cache is here rather than beside its callers because the two things that must agree
//! about it - `ensure_column` and `invalidate_columns` - are both in this module, and #308 was
//! exactly the two of them holding different maps.

use super::*;

/// Add a column to a table that predates it.
///
/// SQLite has no `ADD COLUMN IF NOT EXISTS`, so the column list decides. An
/// existing repository keeps working without a manual migration step.
/// Add a column if the table does not have it. Returns true when this call added it, which is the
/// only moment a caller can know the column is empty and needs filling.
/// Columns of a table, read once per process.
///
/// `PRAGMA table_info` is not free on a table with rows in it: SQLite opens the schema and walks the
/// column list, and `migrate` used to ask for the same table's columns once per column it checked -
/// five times for `changesets` alone. On a repository with a thousand changesets that was thirty
/// milliseconds of every command, which is the whole reason `bench/long_history.py` read a slope: it
/// was timing the schema check, not the commit.
///
/// Cached by (database path, table). Keying on the table alone is only safe while one process opens
/// one database, and that is not a rule anything enforces: the server opens a connection per
/// request, and a caller that ever opens two repositories would find a column present in the first
/// suppressing the ALTER in the second, then fail with "no such column" on a query that should work.
///
/// The cache lives at module scope so `invalidate_columns` can reach the same map. It used to be a
/// `thread_local` declared inside this function, and `invalidate_columns` declared its OWN
/// `thread_local` of a DIFFERENT type (`HashMap<String, Vec<String>>` against
/// `HashMap<(String, String), Vec<String>>`) - so its `remove` deleted from a map nobody ever wrote
/// or read, and the real cache was never cleared (#308). `ensure_column` then looked at a stale list,
/// tried the `ALTER` again, and got "duplicate column", which it swallowed as success.
mod columns_cache {
    use std::cell::RefCell;
    thread_local! {
        /// Column lists, keyed by (database path, table).
        ///
        /// Kept here rather than inside `columns_cached` so `invalidate_columns` can reach it. It
        /// used to be a `thread_local` inside that function, and `invalidate_columns` declared its own
        /// of a DIFFERENT type (`HashMap<String, Vec<String>>` against
        /// `HashMap<(String, String), Vec<String>>`), so its `remove` deleted from a map nobody wrote
        /// and the real cache was never cleared (#308). `ensure_column` then re-read a stale list,
        /// tried the `ALTER` again, and swallowed the resulting "duplicate column" as success.
        pub static CACHE: RefCell<std::collections::HashMap<(String, String), Vec<String>>> =
            RefCell::new(std::collections::HashMap::new());
    }
}

pub(super) fn columns_cached(conn: &Connection, table: &str) -> ZResult<Vec<String>> {
    // The database path is read per call and not cached against the connection.
    //
    // It used to be cached by the connection's address, only inserted and never removed. A closed
    // connection's address is handed to the next one, so a new connection on a different file read
    // the previous path and was then served another database's column list (#308). There is no
    // teardown hook to hang a cleanup on - `Connection` is rusqlite's, with no `Drop` of ours to
    // extend - so the safe answer is not to keep the mapping at all.
    //
    // Measured on a warm in-memory handle: `PRAGMA database_list` costs 1.29 microseconds, and this
    // runs once per (connection, table) rather than once per column, because the result is keyed into
    // CACHE below. That is cheaper than the bug it prevents.
    let db: String = conn
        .query_row("PRAGMA database_list", [], |r| {
            r.get::<_, Option<String>>(2)
        })
        .unwrap_or(None)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ":memory:".to_string());
    let key = (db, table.to_string());
    if let Some(hit) = columns_cache::CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return Ok(hit);
    }
    let cols = table_columns(conn, table)?;
    columns_cache::CACHE.with(|c| c.borrow_mut().insert(key, cols.clone()));
    Ok(cols)
}

pub(super) fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    decl: &str,
) -> ZResult<bool> {
    let existing = columns_cached(conn, table)?;
    if !existing.iter().any(|c| c == column) {
        // The check above and the ALTER below are not one atomic step. Twenty processes starting on a
        // fresh repository all find the column missing and all try to add it; one wins and the rest
        // get "duplicate column name". That is the migration having already happened elsewhere, which
        // is the outcome the caller wanted, so it is success rather than an error.
        //
        // Found by `bench/concurrency.py`, which failed about one run in eight with exactly this
        // message while every other check passed.
        match conn.execute(
            &format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, decl),
            [],
        ) {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(_, Some(ref m)))
                if m.contains("duplicate column") => {}
            Err(e) => return Err(e.into()),
        }
        // The cache said this column was missing and it has just been added, so the cached answer
        // would be wrong for every later check in this process.
        invalidate_columns(table);
        return Ok(true);
    }
    Ok(false)
}

/// Drop the cached column list for a table, in every database this thread has cached.
///
/// The table is the whole identity here: the caller has just changed that table's shape, and a
/// shape change applies to the table wherever it lives. Keeping the database in the filter would
/// mean a second repository opened in the same process never saw its own column being added.
pub(super) fn invalidate_columns(table: &str) {
    columns_cache::CACHE.with(|c| {
        c.borrow_mut().retain(|(_, t), _| t != table);
    });
}

/// Give every committed changeset a generation number, oldest first.
///
/// A row's number is one more than its highest parent's, so a parent has to be filled before its
/// child. Walking the table in creation order is not enough: an import can land a child before its
/// parent, and a merge can reference a row that arrived later. This resolves each row after its
/// parents by working over the dependency order instead of the row order, and a row whose parents
/// are all resolved is settled in the same pass, so one pass settles a whole chain that arrived out
/// of order.
///
/// A parent that is not in this table at all (a shallow import whose base was never brought in)
/// counts as 0, which makes the child a root of what this repository actually holds. That is what a
/// shallow clone means.
pub(super) fn backfill_generation(conn: &Connection) -> ZResult<()> {
    let mut stmt = conn.prepare("SELECT id, parent, parent2 FROM changesets")?;
    let rows: Vec<(String, Option<String>, Option<String>)> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let present: HashSet<String> = rows.iter().map(|(id, _, _)| id.clone()).collect();
    let mut parents: std::collections::HashMap<String, (Option<String>, Option<String>)> = rows
        .into_iter()
        .map(|(id, p1, p2)| (id, (p1, p2)))
        .collect();
    let mut done: std::collections::HashMap<String, i64> = std::collections::HashMap::new();

    // Resolve in rounds. Every round settles at least one row, or the loop stops with what is
    // left, which is a cycle - something a correct repository cannot have and a corrupt one can.
    loop {
        let ready: Vec<String> = parents
            .iter()
            .filter(|(id, _)| !done.contains_key(*id))
            .filter(|(_, (p1, p2))| {
                let ok = |p: &Option<String>| match p {
                    None => true,
                    Some(h) => !present.contains(h) || done.contains_key(h),
                };
                ok(p1) && ok(p2)
            })
            .map(|(id, _)| id.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for id in ready {
            let (p1, p2) = parents.remove(&id).unwrap_or((None, None));
            let gen = |p: &Option<String>| -> i64 {
                p.as_ref().and_then(|h| done.get(h).copied()).unwrap_or(0)
            };
            let g = 1 + gen(&p1).max(gen(&p2));
            conn.execute(
                "UPDATE changesets SET generation = ?2 WHERE id = ?1",
                params![id, g],
            )?;
            done.insert(id, g);
        }
    }
    Ok(())
}

pub fn init_schema(conn: &Connection) -> ZResult<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS objects (
            -- The reference every other table stores. `hash` stays the name for git and for sidecar
            -- files; repeating 64 characters in every row was most of the metadata.
            id         INTEGER PRIMARY KEY,
            hash       TEXT NOT NULL,
            -- 16 bytes of the name. The full 64-character name stays in `hash` for output and
            -- verification; this index exists only to find the row, and a 16-byte key is a quarter
            -- of the old 64-character one. Hash collisions in 128 bits are not a concern at any
            -- repository this store serves; the full name is checked after the index lookup.
            hash_prefix BLOB GENERATED ALWAYS AS (unhex(substr(hash, 1, 32))) VIRTUAL,
            content    BLOB NOT NULL,
            size       INTEGER NOT NULL,
            compressed INTEGER NOT NULL DEFAULT 1,
            created_at INTEGER NOT NULL,
            -- Where the body actually lives when it shares a stream with other objects. NULL means
            -- it is in `content`, which is every object in a repository that never ran `gc --pack`.
            group_id   INTEGER,
            offset     INTEGER,
            length     INTEGER,
            -- 1 when the body lives beside the database instead of in `content`. A large object in a
            -- row is copied by every operation that touches the page, so past the threshold it is a
            -- file with a row that names it.
            sidecar    INTEGER NOT NULL DEFAULT 0,
            -- The base of a delta chain: the `id` of the object this one is a delta against. NULL means
            -- stored whole. A hash here was 64 bytes on every delta; an integer is 8 and resolves in the
            -- same table.
            base_id    INTEGER
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_objects_hash_prefix ON objects(hash_prefix);
        -- A name a changeset mentions but no object row holds. A healthy store has no rows here; a
        -- corrupted backup or a test that writes a synthetic hash does. The reference tables give
        -- such a name a negative id so the view can still return the string and `fsck` can report it.
        CREATE TABLE IF NOT EXISTS dangling_names (
            entry_id INTEGER PRIMARY KEY,
            hash     TEXT NOT NULL UNIQUE
        );
        -- A referenced object that was deleted. The id keeps its name, so a damaged store reports
        -- "MISSING object <hash>" instead of a bare NULL, and gc leaves no row for an object nothing
        -- names (the trigger checks the reference tables first).
        CREATE TABLE IF NOT EXISTS object_tombstones (
            id   INTEGER PRIMARY KEY,
            hash TEXT NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS objects_tombstone AFTER DELETE ON objects BEGIN
            INSERT OR REPLACE INTO object_tombstones(id, hash)
            SELECT OLD.id, OLD.hash
             WHERE EXISTS (SELECT 1 FROM file_versions_bin WHERE hash_id = OLD.id)
                OR EXISTS (SELECT 1 FROM changeset_files_bin WHERE old_id = OLD.id OR new_id = OLD.id)
                OR EXISTS (SELECT 1 FROM branch_tree_bin WHERE hash_id = OLD.id);
        END;
        -- One compressed stream holding several objects, so the compressor can see across them.
        -- A zlib stream cannot, and the shared vocabulary in source files is most of what it costs.
        CREATE TABLE IF NOT EXISTS object_groups (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            packed       BLOB NOT NULL,
            raw_size     INTEGER NOT NULL,
            object_count INTEGER NOT NULL,
            created_at   INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS changesets (
            id         TEXT PRIMARY KEY,
            message    TEXT NOT NULL,
            author     TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            status     TEXT NOT NULL CHECK (status IN ('pending','committed')),
            parent     TEXT,
            parent2    TEXT,
            branch     TEXT NOT NULL DEFAULT 'main',
            -- Signature over this changeset's identity, and the public key it verifies with.
            signature  TEXT,
            signer     TEXT,
            -- The author timezone a git commit was written in. git hashes the author line including
            -- the offset, so an export that writes a different one produces a different commit name
            -- for identical content. NULL means the changeset was made here, not imported.
            tz         TEXT,
            -- Provenance: which session produced this change and why. When an agent
            -- writes most of the code, the reason behind a change is part of the
            -- change; a message alone loses it.
            session    TEXT,
            intent     TEXT,
            -- The git commit this changeset was imported from, so a second import of the same
            -- repository recognises what is already here instead of duplicating it.
            git_commit TEXT,
            git_committer TEXT,
            git_message TEXT,
            -- Commit headers git wrote that the fields above do not carry, `gpgsig` above all.
            -- Keeping them is what lets an export write the same commit object back, signature and
            -- name intact, instead of a byte-different unsigned copy.
            git_extra  TEXT,
            -- Longest distance to a root, so a changeset with no parent is 1 and every child is
            -- one more than its highest parent. Two changesets at the same generation cannot be
            -- ancestors of each other, which is what lets a reachability walk drop a whole level
            -- at once instead of walking it. git, Jujutsu, Sapling and Wren all keep this number
            -- for the same reason. NULL means the row predates the column and has not been
            -- backfilled; readers treat NULL as "unknown" and fall back to the plain walk.
            generation INTEGER
        );
        -- The paths whose changeset recorded only some hunks. The checkout keeps the hunks nobody
        -- named, so the recorded bytes differ from disk on purpose; these rows are what tells the
        -- stale-snapshot guard the difference is the design, not a snapshot left behind by an edit.
        CREATE TABLE IF NOT EXISTS staged_files (
            changeset TEXT NOT NULL,
            path      TEXT NOT NULL,
            PRIMARY KEY (changeset, path)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS changeset_files_bin (
            rowid        INTEGER PRIMARY KEY,
            changeset_id TEXT NOT NULL,
            path         TEXT NOT NULL,
            old_id       INTEGER,
            new_id       INTEGER,
            -- The git mode this path carried: 100644, 100755, or 120000 for a symlink. Null means
            -- 100644.
            mode         TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_cf_path ON changeset_files_bin(path, changeset_id);
        CREATE INDEX IF NOT EXISTS idx_cf_new ON changeset_files_bin(new_id);
        CREATE INDEX IF NOT EXISTS idx_cf_old ON changeset_files_bin(old_id) WHERE old_id IS NOT NULL;
        -- One changeset's file list. Without it every per-changeset reader (rename and copy
        -- detection, the "deleted here" probe in blame) scans the whole path index: `EXPLAIN QUERY
        -- PLAN` said `SCAN cf USING INDEX idx_cf_path` for `WHERE changeset_id = ?1 ORDER BY path`.
        -- `(changeset_id, path)` also answers the view triggers' `WHERE changeset_id = ? AND path = ?`
        -- and makes the order come from the index instead of a temp B-tree. Added in schema 17.
        CREATE INDEX IF NOT EXISTS idx_cf_changeset ON changeset_files_bin(changeset_id, path);
        CREATE VIEW IF NOT EXISTS changeset_files AS
            SELECT cf.rowid AS rowid, cf.changeset_id AS changeset_id, cf.path AS path,
                   COALESCE(old.hash, oldt.hash, oldd.hash) AS old_hash,
                   COALESCE(new.hash, newt.hash, newd.hash) AS new_hash, cf.mode AS mode
            FROM changeset_files_bin cf
            LEFT JOIN objects old ON old.id = cf.old_id
            LEFT JOIN object_tombstones oldt ON oldt.id = cf.old_id
            LEFT JOIN dangling_names oldd ON oldd.entry_id = -cf.old_id
            LEFT JOIN objects new ON new.id = cf.new_id
            LEFT JOIN object_tombstones newt ON newt.id = cf.new_id
            LEFT JOIN dangling_names newd ON newd.entry_id = -cf.new_id;
        CREATE TRIGGER IF NOT EXISTS changeset_files_insert INSTEAD OF INSERT ON changeset_files BEGIN
            INSERT INTO dangling_names(hash)
                SELECT NEW.old_hash WHERE NEW.old_hash IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.old_hash, 1, 32)) AND hash = NEW.old_hash)
                ON CONFLICT(hash) DO NOTHING;
            INSERT INTO dangling_names(hash)
                SELECT NEW.new_hash WHERE NEW.new_hash IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.new_hash, 1, 32)) AND hash = NEW.new_hash)
                ON CONFLICT(hash) DO NOTHING;
            DELETE FROM changeset_files_bin WHERE changeset_id = NEW.changeset_id AND path = NEW.path;
            INSERT INTO changeset_files_bin(changeset_id, path, old_id, new_id, mode)
            VALUES (NEW.changeset_id, NEW.path,
                    CASE WHEN NEW.old_hash IS NULL THEN NULL ELSE
                      COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.old_hash, 1, 32)) AND hash = NEW.old_hash),
                               -(SELECT entry_id FROM dangling_names WHERE hash = NEW.old_hash)) END,
                    CASE WHEN NEW.new_hash IS NULL THEN NULL ELSE
                      COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.new_hash, 1, 32)) AND hash = NEW.new_hash),
                               -(SELECT entry_id FROM dangling_names WHERE hash = NEW.new_hash)) END,
                    CASE WHEN NEW.mode = '100644' THEN NULL ELSE NEW.mode END);
        END;
        CREATE TRIGGER IF NOT EXISTS changeset_files_delete INSTEAD OF DELETE ON changeset_files BEGIN
            DELETE FROM changeset_files_bin WHERE changeset_id = OLD.changeset_id AND path = OLD.path;
        END;
        CREATE TRIGGER IF NOT EXISTS changeset_files_update INSTEAD OF UPDATE ON changeset_files BEGIN
            INSERT INTO dangling_names(hash)
                SELECT NEW.old_hash WHERE NEW.old_hash IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.old_hash, 1, 32)) AND hash = NEW.old_hash)
                ON CONFLICT(hash) DO NOTHING;
            INSERT INTO dangling_names(hash)
                SELECT NEW.new_hash WHERE NEW.new_hash IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.new_hash, 1, 32)) AND hash = NEW.new_hash)
                ON CONFLICT(hash) DO NOTHING;
            UPDATE changeset_files_bin
               SET old_id = CASE WHEN NEW.old_hash IS NULL THEN NULL ELSE
                      COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.old_hash, 1, 32)) AND hash = NEW.old_hash),
                               -(SELECT entry_id FROM dangling_names WHERE hash = NEW.old_hash)) END,
                   new_id = CASE WHEN NEW.new_hash IS NULL THEN NULL ELSE
                      COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.new_hash, 1, 32)) AND hash = NEW.new_hash),
                               -(SELECT entry_id FROM dangling_names WHERE hash = NEW.new_hash)) END,
                   mode = NEW.mode
             WHERE changeset_id = OLD.changeset_id AND path = OLD.path;
        END;
        -- A git-lfs lock: one path held by one owner until it is released. git-lfs uses these so two
        -- people do not edit the same binary at once, and the format is a table rather than a file so
        -- that a lock survives a backup and a restore, which is what the drill in bench/backup_remote.py
        -- checks.
        CREATE TABLE IF NOT EXISTS lfs_locks (
            id         TEXT PRIMARY KEY,
            path       TEXT NOT NULL UNIQUE,
            owner      TEXT NOT NULL,
            refname    TEXT,
            locked_at  INTEGER NOT NULL
        );
        -- The row is (path, version, object id). The view joins `objects` back to the name so every
        -- caller reads the columns it always read; the triggers resolve a name on write.
        CREATE TABLE IF NOT EXISTS file_versions_bin (
            path         TEXT NOT NULL,
            version      INTEGER NOT NULL,
            hash_id      INTEGER NOT NULL,
            changeset_id TEXT NOT NULL,
            created_at   INTEGER NOT NULL,
            PRIMARY KEY (path, version)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_fv_hash ON file_versions_bin(hash_id);
        CREATE VIEW IF NOT EXISTS file_versions AS
            SELECT fv.path AS path, fv.version AS version,
                   COALESCE(o.hash, t.hash, d.hash) AS hash, fv.changeset_id AS changeset_id,
                   fv.created_at AS created_at
            FROM file_versions_bin fv
            LEFT JOIN objects o ON o.id = fv.hash_id
            LEFT JOIN object_tombstones t ON t.id = fv.hash_id
            LEFT JOIN dangling_names d ON d.entry_id = -fv.hash_id;
        CREATE TRIGGER IF NOT EXISTS file_versions_insert INSTEAD OF INSERT ON file_versions BEGIN
            INSERT INTO dangling_names(hash)
                SELECT NEW.hash WHERE NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash)
                ON CONFLICT(hash) DO NOTHING;
            INSERT OR REPLACE INTO file_versions_bin(path, version, hash_id, changeset_id, created_at)
            VALUES (NEW.path, NEW.version,
                    COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash),
                             -(SELECT entry_id FROM dangling_names WHERE hash = NEW.hash)),
                    NEW.changeset_id, NEW.created_at);
        END;
        CREATE TRIGGER IF NOT EXISTS file_versions_delete INSTEAD OF DELETE ON file_versions BEGIN
            DELETE FROM file_versions_bin WHERE path = OLD.path AND version = OLD.version;
        END;
        CREATE TRIGGER IF NOT EXISTS file_versions_update INSTEAD OF UPDATE ON file_versions BEGIN
            INSERT INTO dangling_names(hash)
                SELECT NEW.hash WHERE NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash)
                ON CONFLICT(hash) DO NOTHING;
            UPDATE file_versions_bin
               SET hash_id = COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash),
                                      -(SELECT entry_id FROM dangling_names WHERE hash = NEW.hash)),
                   changeset_id = NEW.changeset_id, created_at = NEW.created_at
             WHERE path = OLD.path AND version = OLD.version;
        END;
        -- Blame is stored as ranges, not as one row per line.
        --
        -- A row per line repeats the changeset, the author and the timestamp for every line of
        -- every file. On this project that was 62,824 rows carrying one distinct changeset: 90% of
        -- the database held the same three values over and over, and the two indexes over them
        -- doubled it. A range says the same thing once: these lines, from this changeset.
        --
        -- `author` and `committed_at` are not stored here at all. They live on `changesets`, keyed
        -- by id, and a reader joins for them. Duplicating a value that has one home is how a
        -- database ends up mostly repetition.
        CREATE TABLE IF NOT EXISTS blame_ranges (
            path         TEXT NOT NULL,
            start_line   INTEGER NOT NULL,
            end_line     INTEGER NOT NULL,
            changeset_id TEXT NOT NULL,
            PRIMARY KEY (path, start_line)
        ) WITHOUT ROWID;
        -- Values derived from a changeset and the values of its parents. A kind owns its encoding
        -- and computation (see repo::derived); the store keeps one row per kind, version and
        -- changeset, so adding a kind does not add a table. `value` is compressed because another
        -- copy of the same derived ranges would otherwise raise the stored bytes per file.
        -- `state` says whether the value was computed when the changeset was appended (eager) or
        -- on first request (lazy).
        CREATE TABLE IF NOT EXISTS derived_data (
            kind         TEXT NOT NULL,
            version      INTEGER NOT NULL,
            changeset_id TEXT NOT NULL,
            value        BLOB NOT NULL,
            state        TEXT NOT NULL CHECK (state IN ('eager','lazy')),
            PRIMARY KEY (kind, version, changeset_id)
        ) WITHOUT ROWID;
        -- No working_copy table: committed content already lives in `objects`
        -- and duplicating it doubled disk usage for nothing.
        CREATE TABLE IF NOT EXISTS branches (
            name        TEXT PRIMARY KEY,
            head        TEXT,
            created_at  INTEGER NOT NULL,
            from_branch TEXT,
            -- The tree this branch's head holds, named by its own content.
            --
            -- A branch used to own a row per path in `branch_tree_bin`, so creating one on a
            -- 100,000-file tree copied 100,000 rows through a view with three subqueries per row:
            -- measured 10.4 s and 6.4 MB, against git's 197 bytes for the same branch. The tree is
            -- immutable and content-addressed now, and a branch just names one, which is how git,
            -- jujutsu and Dolt all model it. NULL means the branch predates this column; its tree is
            -- filled from its head on first read.
            tree_id     TEXT
        );
        -- A protected branch refuses a write that no approve token has signed off. The refusal lives
        -- beside the push rather than in a hook, because a hook is a program an operator has to
        -- install, and a gate nobody installs is not a gate.
        CREATE TABLE IF NOT EXISTS approvals (
            changeset_id TEXT NOT NULL,
            branch       TEXT NOT NULL,
            signer       TEXT NOT NULL,
            created_at   INTEGER NOT NULL,
            PRIMARY KEY (changeset_id, signer)
        );
        CREATE TABLE IF NOT EXISTS tags (
            name         TEXT PRIMARY KEY,
            changeset_id TEXT NOT NULL,
            message      TEXT,
            created_at   INTEGER NOT NULL,
            -- An Ed25519 signature over the tag's name and the changeset it resolved to, and the
            -- public key it verifies against. Both NULL for a tag made without `--sign`: an
            -- unsigned tag is a name, not a claim. The signature is stored with the row rather
            -- than in a ref because the ref does not exist until an export writes one.
            signature    TEXT,
            signer       TEXT,
            -- The raw git tag object an annotated tag arrived as, hex encoded, so `git export`
            -- can write it back byte for byte and a signature over it still verifies. NULL for a
            -- lightweight tag and for a tag gesta made itself.
            git_tag      TEXT
        );
        CREATE TABLE IF NOT EXISTS ignore_rules (
            pattern TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS operations (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            parent_op  INTEGER,
            kind       TEXT NOT NULL,
            target     TEXT,
            detail     TEXT,
            snapshot   TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            -- Set when the operation has been undone. Keeping the row instead of deleting
            -- it is what makes undo reversible: a second undo walks further back, and a
            -- redo can step forward again.
            undone     INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS remotes (
            name  TEXT PRIMARY KEY,
            url   TEXT NOT NULL,
            token TEXT,
            pin   TEXT
        );
        CREATE TABLE IF NOT EXISTS remote_refs (
            remote       TEXT NOT NULL,
            branch       TEXT NOT NULL,
            changeset_id TEXT NOT NULL,
            updated_at   INTEGER NOT NULL,
            PRIMARY KEY (remote, branch)
        );
        CREATE TABLE IF NOT EXISTS deltas (
            hash       TEXT PRIMARY KEY,
            base       TEXT NOT NULL,
            payload    BLOB NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS worktree_cache (
            path  TEXT PRIMARY KEY,
            mtime INTEGER NOT NULL,
            size  INTEGER NOT NULL,
            hash  BLOB NOT NULL,
            -- Which rule produced this row. A cached hash is a claim that a byte sequence hashes to
            -- it; change how the hash is computed (line endings, normalisation) and every existing row
            -- is a claim about a rule that no longer applies.
            --
            -- Measured: with the hash in this table overwritten and the file untouched on disk,
            -- `status` reports "modified" and says `1 from the stat cache, 0 re-hashed`. Nothing in the
            -- row said which rule produced the value, so nothing could tell a warm cache from a stale
            -- one. Default 0 marks rows written before this column existed; those are discarded rather
            -- than trusted.
            cache_version INTEGER NOT NULL DEFAULT 0
        ) WITHOUT ROWID;
        -- Changesets whose parent was deliberately left out of a shallow clone. A
        -- row here turns "missing parent" into "boundary", which is the difference
        -- between a partial history and a damaged one.
        CREATE TABLE IF NOT EXISTS shallow_roots (
            changeset_id TEXT PRIMARY KEY,
            branch       TEXT NOT NULL,
            created_at   INTEGER NOT NULL
        );
        -- The head tree a shallow clone was given, so an object the working tree needs
        -- is not mistaken for an orphan. Without this, `fsck --prune` would delete
        -- files that are on disk and correct.
        CREATE TABLE IF NOT EXISTS snapshot_objects (
            path TEXT PRIMARY KEY,
            hash TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS repo_state (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        -- Which changesets touched a path. `rename_history` asks this to find the changeset that
        -- moved a file, and the table has one row per file per changeset, so without an index the
        -- question scans every file of every commit ever made. `EXPLAIN QUERY PLAN` said exactly
        -- that: `SCAN changeset_files`. The table's primary key is (changeset_id, path), so a
        -- lookup by path alone cannot use it.
        -- The orphan sweep asks "is this object named by any changeset file" once per object, on both
        -- columns. Without these it was a full scan of `changeset_files` per object: measured on 5,000
        -- objects, 492 ms for the query - and on 20,000, 8,561 ms, which was the whole cost of `fsck`.
        -- With them, 1 ms. It is the most-run query in `gc` and in the cheap half of `fsck`.
        -- The committed tree of each branch, kept up to date as changesets land.
        -- Rebuilding it from the whole history costs about 2 ms on a 2000 file
        -- repository and `status` needs it on every run. `fsck` compares this
        -- table against a rebuild, so a drift is detectable rather than silent.
        -- The committed tree, as an immutable value addressed by its own name.
        --
        -- Keyed by `tree_id` rather than by branch. Two branches holding the same tree share these
        -- rows, and a commit writes a new tree that differs from its parent in the paths it touched.
        -- The old shape keyed by branch meant every branch owned a full copy, and the copy ran
        -- through a view trigger with three subqueries per row.
        CREATE TABLE IF NOT EXISTS tree_entries (
            tree_id TEXT NOT NULL,
            path    TEXT NOT NULL,
            hash_id INTEGER NOT NULL,
            PRIMARY KEY (tree_id, path)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS tree_entry_modes (
            tree_id TEXT NOT NULL,
            path    TEXT NOT NULL,
            mode    TEXT NOT NULL DEFAULT '100644',
            PRIMARY KEY (tree_id, path)
        ) WITHOUT ROWID;

        -- One commit's changes, as an overlay over its parent's tree.
        --
        -- A tree is a chain of these. `hash_id` NULL is a deletion, which is what stops a read from
        -- walking past a removed path into the parent and resurrecting it. A commit writes one row
        -- per path it touched, so the statement count follows the change rather than the tree, which
        -- is the property `committing_after_a_long_history_runs_the_same_statements` pins.
        CREATE TABLE IF NOT EXISTS tree_nodes (
            tree_id TEXT PRIMARY KEY,
            parent  TEXT,
            -- The changeset whose tree this is, when it is a head's tree. A refresh reads this to
            -- answer "does the branch already name its head's tree" without walking history.
            head_changeset TEXT,
            -- 1 once the chain has been folded into `tree_entries`, so a read stops here.
            folded  INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS tree_delta (
            tree_id TEXT NOT NULL,
            path    TEXT NOT NULL,
            hash_id INTEGER,
            mode    TEXT NOT NULL DEFAULT '100644',
            PRIMARY KEY (tree_id, path)
        ) WITHOUT ROWID;
        -- A whole tree in one blob, keyed by the tree value's own name: the tree is immutable, so
        -- the blob can never go stale, and a copy of it costs one buffer read instead of 100,000
        -- row conversions. See `treepack` for the format and the measurement behind it.
        CREATE TABLE IF NOT EXISTS tree_pack (
            tree_id TEXT PRIMARY KEY,
            count   INTEGER NOT NULL,
            bytes   BLOB NOT NULL
        ) WITHOUT ROWID;
        -- The stat cache as one blob, so a scan copies a buffer instead of converting 100,000 rows
        -- and filling a hash map it reads once. One row, and it exists only while it matches the
        -- table: every writer deletes it in the same transaction that writes `worktree_cache`, so a
        -- blob that is present is a blob built from the whole table.
        CREATE TABLE IF NOT EXISTS cache_pack (
            only_row INTEGER PRIMARY KEY CHECK (only_row = 1),
            count    INTEGER NOT NULL,
            bytes    BLOB NOT NULL
        ) WITHOUT ROWID;
        -- Dirty stat-cache updates layered over an unchanged `cache_pack`/`worktree_cache`
        -- base. A watched scan writes only the touched paths here, so the base blob is not
        -- rewritten on every edit. `deleted = 1` masks a path from the base; reads merge
        -- base then patch. The base writers clear it with the pack; gc drops orphans.
        CREATE TABLE IF NOT EXISTS cache_patch (
            path          TEXT PRIMARY KEY,
            mtime         INTEGER NOT NULL,
            size          INTEGER NOT NULL,
            hash          BLOB NOT NULL,
            cache_version INTEGER NOT NULL,
            deleted       INTEGER NOT NULL DEFAULT 0
        ) WITHOUT ROWID;

        CREATE TABLE IF NOT EXISTS branch_tree_bin (
            branch  TEXT NOT NULL,
            path    TEXT NOT NULL,
            hash_id INTEGER NOT NULL,
            PRIMARY KEY (branch, path)
        ) WITHOUT ROWID;
        -- The view's definition changed when the tree became a value. A database created before
        -- that keeps the old definition, which reads `branch_tree_bin` only and would answer an
        -- empty tree for every branch that names a `tree_id`, so it is dropped and recreated rather
        -- than left to `CREATE VIEW IF NOT EXISTS` to skip.
        -- The view's definition changed when the tree became a value, so it is dropped and
        -- recreated. That is safe inside this migration because `migrate` runs under a write
        -- transaction and only when `user_version` is behind, so one connection does it.
        --
        -- A plain `DROP` is not safe against a reader on another connection: twenty processes
        -- opening a fresh repository at once answers `no such table: branch_tree` to whichever
        -- finishes its read between the drop and the create. Measured on
        -- `bench/concurrency.py`: 3/8 checks passed with the bare drop, 8/8 with the view created in
        -- the same statement batch below.
        -- The view is redefined only when it is the OLD definition. A blanket `DROP` here is
        -- destructive to a reader on another connection: `init_schema` runs on every open, so a
        -- second server or a second process removes `branch_tree` while the first is reading it and
        -- the client sees `no such table: main.branch_tree`. Measured on the gate step
        -- `two servers write one store without loss`: 23 of 24 writes landed and one answered 500.
        --
        -- `branch_tree` is created with `CREATE VIEW IF NOT EXISTS` a few hundred lines below, so
        -- the drop only has to happen for a store whose view still reads `branch_tree_bin` alone.
        -- A view at the current definition is left untouched, which makes this statement safe to run
        -- beside a reader.
        DROP VIEW IF EXISTS branch_tree_old_shape;
        DROP TRIGGER IF EXISTS branch_tree_insert;
        DROP TRIGGER IF EXISTS branch_tree_delete;
        DROP TRIGGER IF EXISTS branch_tree_update;
        -- The committed tree of each branch, resolved through a chain of overlays.
        --
        -- A branch names a `tree_id`. That tree is a chain: the rows this commit changed, then its
        -- parent's, until a folded tree or the root. The view walks the chain and keeps the first
        -- row seen for each path, because that is the newest one. A deletion is carried as a row
        -- with no hash, so it wins the ranking and the parent's version never comes back.
        --
        -- Every caller still says `SELECT path, hash FROM branch_tree WHERE branch = ?1` and gets
        -- the right answer, which is why the shape was kept instead of rewriting twelve readers.
        -- The old `branch_tree_bin` rows of a pre-v8 store are the last branch of the UNION, for a
        -- branch that has not been read since the upgrade.
        CREATE VIEW IF NOT EXISTS branch_tree AS
        WITH RECURSIVE chain(branch, tree_id, depth) AS (
            SELECT name, tree_id, 0 FROM branches WHERE tree_id IS NOT NULL
            UNION ALL
            SELECT c.branch, n.parent, c.depth + 1
              FROM tree_nodes n
              JOIN chain c ON n.tree_id = c.tree_id
             WHERE n.parent IS NOT NULL AND n.folded = 0 AND c.depth < 256
        ),
        cand AS (
            SELECT c.branch AS branch, c.depth AS depth, d.path AS path, d.hash_id AS hash_id
              FROM chain c JOIN tree_delta d ON d.tree_id = c.tree_id
            UNION ALL
            SELECT c.branch AS branch, c.depth AS depth, e.path AS path, e.hash_id AS hash_id
              FROM chain c JOIN tree_entries e ON e.tree_id = c.tree_id
            UNION ALL
            SELECT bt.branch AS branch, 0 AS depth, bt.path AS path, bt.hash_id AS hash_id
              FROM branch_tree_bin bt
              JOIN branches b ON b.name = bt.branch AND b.tree_id IS NULL
        ),
        ranked AS (
            SELECT branch, path, hash_id,
                   ROW_NUMBER() OVER (PARTITION BY branch, path ORDER BY depth) AS rn
              FROM cand
        )
        SELECT r.branch AS branch, r.path AS path,
               COALESCE(o.hash, t.hash, g.hash) AS hash
          FROM ranked r
          LEFT JOIN objects o ON o.id = r.hash_id
          LEFT JOIN object_tombstones t ON t.id = r.hash_id
          LEFT JOIN dangling_names g ON g.entry_id = -r.hash_id
         WHERE r.rn = 1 AND r.hash_id IS NOT NULL;

        -- A write to the view edits the tree the branch names, which keeps every existing writer
        -- working: `INSERT OR REPLACE INTO branch_tree(branch, path, hash)` still means "this branch
        -- holds this content at this path now".
        CREATE TRIGGER IF NOT EXISTS branch_tree_insert INSTEAD OF INSERT ON branch_tree BEGIN
            INSERT INTO dangling_names(hash)
                SELECT NEW.hash WHERE NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash)
                ON CONFLICT(hash) DO NOTHING;
            UPDATE branches SET tree_id = 'direct:' || NEW.branch
             WHERE name = NEW.branch AND tree_id IS NULL;
            INSERT INTO tree_nodes(tree_id, parent, folded)
                SELECT DISTINCT COALESCE((SELECT tree_id FROM branches WHERE name = NEW.branch),
                                         'direct:' || NEW.branch), NULL, 1
                ON CONFLICT(tree_id) DO NOTHING;
            INSERT OR REPLACE INTO tree_delta(tree_id, path, hash_id, mode)
            VALUES(COALESCE((SELECT tree_id FROM branches WHERE name = NEW.branch), 'direct:' || NEW.branch),
                   NEW.path,
                   COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash),
                            -(SELECT entry_id FROM dangling_names WHERE hash = NEW.hash)),
                   '100644');
        END;
        CREATE TRIGGER IF NOT EXISTS branch_tree_delete INSTEAD OF DELETE ON branch_tree BEGIN
            DELETE FROM tree_delta
             WHERE tree_id = (SELECT tree_id FROM branches WHERE name = OLD.branch)
               AND path = OLD.path;
            DELETE FROM tree_entries
             WHERE tree_id = (SELECT tree_id FROM branches WHERE name = OLD.branch)
               AND path = OLD.path;
        END;

        -- The mode beside the content name, resolved the same way.
        CREATE VIEW IF NOT EXISTS branch_tree_modes_v AS
        WITH RECURSIVE chain(branch, tree_id, depth) AS (
            SELECT name, tree_id, 0 FROM branches WHERE tree_id IS NOT NULL
            UNION ALL
            SELECT c.branch, n.parent, c.depth + 1
              FROM tree_nodes n
              JOIN chain c ON n.tree_id = c.tree_id
             WHERE n.parent IS NOT NULL AND n.folded = 0 AND c.depth < 256
        ),
        cand AS (
            SELECT c.branch AS branch, c.depth AS depth, d.path AS path, d.mode AS mode
              FROM chain c JOIN tree_delta d ON d.tree_id = c.tree_id
            UNION ALL
            SELECT c.branch AS branch, c.depth AS depth, e.path AS path,
                   COALESCE(m.mode, '100644') AS mode
              FROM chain c JOIN tree_entries e ON e.tree_id = c.tree_id
              LEFT JOIN tree_entry_modes m ON m.tree_id = e.tree_id AND m.path = e.path
            UNION ALL
            SELECT bt.branch AS branch, 0 AS depth, bt.path AS path, bt.mode AS mode
              FROM branch_tree_modes bt
              JOIN branches b ON b.name = bt.branch AND b.tree_id IS NULL
        ),
        ranked AS (
            SELECT branch, path, mode,
                   ROW_NUMBER() OVER (PARTITION BY branch, path ORDER BY depth) AS rn
              FROM cand
        )
        SELECT branch, path, mode FROM ranked WHERE rn = 1;

        -- The mode of each path in a branch tree. `branch_tree` stores the content name only; a
        -- mode is not content, and recomputing the whole tree from history on every commit made the
        -- cost of a commit grow with the history (the gate caught 93 statements at 10 changesets
        -- against 383 at 300). This table is maintained beside `branch_tree` in the same commit.
        CREATE TABLE IF NOT EXISTS branch_tree_modes (
            branch TEXT NOT NULL,
            path   TEXT NOT NULL,
            mode   TEXT NOT NULL DEFAULT '100644',
            PRIMARY KEY (branch, path)
        ) WITHOUT ROWID;

        -- Content-defined chunks for cross-file deduplication. A large object is split into
        -- variable-size chunks by a rolling hash; each unique chunk is stored once and every
        -- object that contains it references it here. Two files that share a region (even if
        -- they differ elsewhere) store that region once.
        CREATE TABLE IF NOT EXISTS chunks (
            chunk_hash TEXT PRIMARY KEY,
            chunk_data BLOB NOT NULL,
            chunk_size INTEGER NOT NULL,
            compressed INTEGER NOT NULL DEFAULT 0,
            -- When set, `chunk_data` holds a git delta against this chunk instead of the content:
            -- a large binary edited by a few bytes shares almost every byte with its previous
            -- version, and a delta costs the edit rather than the chunk.
            delta_base TEXT
        );
        -- Maps a content-addressed object to its ordered chunk sequence. An object stored whole
        -- has no rows here; an object stored as chunks has one row per chunk in order.
        CREATE TABLE IF NOT EXISTS file_chunks (
            object_hash TEXT NOT NULL,
            chunk_index INTEGER NOT NULL,
            chunk_hash  TEXT NOT NULL,
            chunk_offset INTEGER NOT NULL,
            chunk_length INTEGER NOT NULL,
            PRIMARY KEY (object_hash, chunk_index),
            FOREIGN KEY (chunk_hash) REFERENCES chunks(chunk_hash)
        );
        CREATE INDEX IF NOT EXISTS idx_file_chunks_object ON file_chunks(object_hash);
        CREATE INDEX IF NOT EXISTS idx_file_chunks_chunk ON file_chunks(chunk_hash);
        -- The latest version of a path, and the one before it, are asked for on every commit that
        -- touches the file. An index on `path` alone cannot answer `ORDER BY version DESC LIMIT 1`
        -- without reading every version of that path and sorting them, so the cost of a commit grew
        -- with the history of the file. Measured on a 10000 commit history: 11.6 ms per lookup,
        -- 10015 rows read, for the one row the caller asked for.
        CREATE INDEX IF NOT EXISTS idx_cs_status ON changesets(status, created_at);
        CREATE INDEX IF NOT EXISTS idx_cs_parent ON changesets(parent);
        -- Supports generation-bounded ancestry scans in the commit graph without a table walk.
        CREATE INDEX IF NOT EXISTS idx_cs_generation ON changesets(generation, created_at);
        -- Choosing a delta base asks for the objects closest in size to a new one, so the
        -- range has to be an index lookup. Without this the query scans every object in the
        -- repository, which made the cost of a commit grow with the size of the store:
        -- measured at 1000 changesets, a commit went from 12.9 ms to 40.7 ms, 3.14x, and the
        -- gate's `long_history` step is what caught it.
        -- `(size, created_at)` serves both halves of the base search: the range on size and the
        -- recent-first order within it. `objects` is a WITHOUT ROWID table keyed by hash, so there
        -- is no rowid to order by; `created_at` is the column that says when the body was written.
        CREATE INDEX IF NOT EXISTS idx_objects_size_recent ON objects(size, created_at DESC) WHERE base_id IS NULL;
        "#,
    )?;

    // Columns added after the first release. A repository created by an older
    // build has the table but not the column, so the schema step upgrades it in
    // place instead of asking the operator to run a migration.
    let _ = ensure_column(conn, "remotes", "pin", "TEXT")?;
    Ok(())
}

/// Upgrade a database created before v0.3 (uncompressed TEXT objects, no
/// operation log, no tags, no remotes). Returns true when it migrated.
pub fn migrate(conn: &Connection) -> ZResult<bool> {
    let obj_cols = table_columns(conn, "objects")?;
    if obj_cols.is_empty() {
        return Ok(false); // fresh database; init_schema creates the full shape
    }
    // The whole body below is idempotent DDL: 28 CREATE IF NOT EXISTS statements plus a dozen column
    // probes. Running it on every open is a fixed pile of write transactions, and a write transaction
    // is far more expensive on a large database with a dirty WAL than on a small one - so a store that
    // grew to 1000 commits paid 31 ms per open for work that changed nothing, against 6.7 ms at 100.
    // That read as "the cost of a commit grows with the history".
    //
    // user_version records the shape this code already produced. A database at SCHEMA_VERSION skips
    // the body; anything older runs it and is stamped.
    let found: i64 = conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?;
    // A store written by a newer binary is refused, not opened. Without this the two numbers compare
    // in one direction only, so downgrading reads a shape this code does not know as if it were its
    // own: the tables it inherits happen to exist, the columns it selects happen to be there, and the
    // rows it writes land in a shape the newer binary will not expect back. Silently is the problem;
    // a message naming both numbers is the whole fix.
    if found > SCHEMA_VERSION {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::TooNew,
            format!(
                "this repository was written by a newer gesta (store schema {found}); this binary \
                 understands up to {SCHEMA_VERSION}. Upgrade gesta, or open the repository with the \
                 version that wrote it"
            ),
        )));
    }
    if found >= SCHEMA_VERSION {
        return Ok(false);
    }
    // The whole migration is one transaction, including the `DROP VIEW` that the tree-shaped view
    // needs. Without it twenty processes opening a fresh repository at once interleave: one drops
    // `branch_tree`, another answers `no such table: branch_tree` before the recreate, and a third
    // creates it under the definition the first was removing. Measured on `bench/concurrency.py`:
    // 3/8 checks passed before this, 8/8 after. `IMMEDIATE` rather than a deferred begin so the
    // write lock is taken at the start rather than on the first statement, which is what stops two
    // migrators from both deciding they are the one that should run it.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = migrate_body(conn);
    match outcome {
        Ok(changed) => {
            conn.execute_batch("COMMIT")?;
            Ok(changed)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn migrate_body(conn: &Connection) -> ZResult<bool> {
    let obj_cols = table_columns(conn, "objects")?;
    let _t_idx = std::time::Instant::now();

    // A store whose `branch_tree` view still reads `branch_tree_bin` alone predates the tree being
    // a value. That definition has to go before `init_schema` creates the current one, and this is
    // the only place it can safely happen: `migrate` runs once, inside a write transaction, while
    // `init_schema` runs on every open and dropping from there removes a view another connection may
    // be reading. The gate step `two servers write one store without loss` is what found that:
    // 23 of 24 writes landed and one answered `no such table: main.branch_tree`.
    let old_shape: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='view' AND name='branch_tree'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(sql) = old_shape {
        if !sql.contains("tree_delta") {
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS branch_tree_insert;
                 DROP TRIGGER IF EXISTS branch_tree_delete;
                 DROP TRIGGER IF EXISTS branch_tree_update;
                 DROP VIEW IF EXISTS branch_tree;",
            )?;
        }
    }

    // The tree a branch names. A store written before this shape has no column, and
    // `CREATE TABLE IF NOT EXISTS` above does not add one to a table that already exists, so the
    // column is added here. Every branch then starts with `tree_id` NULL, which the read path fills
    // from its head on first access.
    if !table_columns(conn, "branches")?.contains(&"tree_id".to_string()) {
        conn.execute_batch("ALTER TABLE branches ADD COLUMN tree_id TEXT")?;
    }

    // `checkpoints` reached schema 9 holding a changeset id and a digest, before 0.14.0 shipped and
    // before anyone depended on it. A checkpoint is a record of a working tree, not a change to it,
    // and the table that said otherwise is dropped rather than migrated: a row naming a changeset
    // cannot be turned into a manifest, and the rows to lose are snapshots of a tree that was never
    // committed.
    let ckpt_cols = table_columns(conn, "checkpoints")?;
    if !ckpt_cols.is_empty() && !ckpt_cols.iter().any(|c| c == "manifest") {
        conn.execute_batch("DROP TABLE checkpoints")?;
    }

    // Tables added after a database was created. Each is created once and then
    // filled from history, so an existing repository upgrades on first open
    // instead of failing with "no such table".
    let mut changed = false;
    for (table, ddl) in [
        (
            "branch_tree",
            "CREATE TABLE IF NOT EXISTS branch_tree (
                branch TEXT NOT NULL,
                path   TEXT NOT NULL,
                hash   TEXT NOT NULL,
                PRIMARY KEY (branch, path)
            )",
        ),
        (
            // A place an agent can return to. The changeset holds the tree; this row holds why it
            // was taken and which session it belongs to, so a session that died mid-edit can be
            // resumed by the session id it was given rather than by guessing at timestamps.
            "checkpoints",
            "CREATE TABLE IF NOT EXISTS checkpoints (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                session    TEXT,
                branch     TEXT NOT NULL,
                head       TEXT,
                manifest   TEXT NOT NULL,
                note       TEXT NOT NULL,
                files      INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            )",
        ),
        (
            "checkpoints_by_session",
            "CREATE INDEX IF NOT EXISTS checkpoints_by_session ON checkpoints(session, id)",
        ),
        (
            "stashes",
            "CREATE TABLE IF NOT EXISTS stashes (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                message    TEXT NOT NULL,
                author     TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )",
        ),
        (
            "subrepos",
            "CREATE TABLE IF NOT EXISTS subrepos (
                path       TEXT PRIMARY KEY,
                remote     TEXT NOT NULL,
                pinned     TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL
            )",
        ),
        (
            "bisect",
            "CREATE TABLE IF NOT EXISTS bisect (
                id         INTEGER PRIMARY KEY CHECK (id = 1),
                good       TEXT NOT NULL,
                bad        TEXT NOT NULL,
                candidates TEXT NOT NULL,
                current    TEXT,
                steps      INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            )",
        ),
        (
            "rebase",
            "CREATE TABLE IF NOT EXISTS rebase (
                id            INTEGER PRIMARY KEY CHECK (id = 1),
                branch        TEXT NOT NULL,
                onto          TEXT NOT NULL,
                pending       TEXT NOT NULL,
                current       TEXT,
                done          TEXT NOT NULL,
                original_head TEXT,
                created_at    INTEGER NOT NULL
            )",
        ),
    ] {
        if table_columns(conn, table)?.is_empty() {
            conn.execute_batch(ddl)?;
            changed = true;
        }
    }

    // The operations table gained a flag for undone rows, so undo can be walked in both
    // directions. A repository created before it needs the column added.
    if !table_columns(conn, "operations")?.is_empty()
        && !table_columns(conn, "operations")?
            .iter()
            .any(|c| c == "undone")
    {
        conn.execute_batch("ALTER TABLE operations ADD COLUMN undone INTEGER NOT NULL DEFAULT 0")?;
        changed = true;
    }

    // Provenance columns, for a repository created before they existed.
    for col in ["session", "intent"] {
        if !table_columns(conn, "changesets")?.iter().any(|c| c == col) {
            conn.execute_batch(&format!("ALTER TABLE changesets ADD COLUMN {} TEXT", col))?;
            changed = true;
        }
    }

    if !obj_cols.iter().any(|c| c == "compressed") {
        conn.execute_batch("ALTER TABLE objects ADD COLUMN compressed INTEGER NOT NULL DEFAULT 0")?;
        changed = true;
    }

    // The base of a delta chain: the object this one is a delta against. NULL means stored whole.
    // A chain is built when a new file shares a large prefix with an existing object; the newest
    // object stores the delta and points to the base. A chain has no cycles because every base is
    // older than the object that points to it, and the depth is capped by MAX_DELTA_DEPTH.
    let _ = ensure_column(conn, "objects", "base_id", "INTEGER")?;
    // Added after `changesets` shipped, so a repository that predates it needs the column and
    // every existing row backfilled. NULL is the marker for "not yet computed": a reader that
    // sees it falls back to the plain walk rather than trusting a number that is not there.
    // The column is new, or a previous run added it and stopped before filling it. Either way the
    // marker is the same: a committed row with no number. Checking the rows rather than only the
    // column is what makes this idempotent, and it is what repairs a repository whose first
    // migration was interrupted. A parent that is not in the table (a shallow import) counts
    // as generation 0, which is what a shallow root is.
    let _ = ensure_column(conn, "changesets", "generation", "INTEGER")?;
    // Asking whether anything is unfilled, not how many. `COUNT(*) ... WHERE generation IS NULL`
    // has no index to help it and no early exit: SQLite reads every row of `changesets` to produce a
    // number, and `migrate` runs on every command, so the cost of opening the repository grew with
    // the length of its history. `EXPLAIN QUERY PLAN` said `SCAN changesets` at both 100 and 1000
    // commits; measured, `migrate` went from 6 ms to 31 ms over that range on an unchanged
    // repository, and that was the whole slope `bench/long_history.py` was reporting.
    //
    // `SELECT 1 ... LIMIT 1` stops at the first row it finds, so the common answer - nothing to do -
    // is O(1) once the table has a row at all, and the slow answer only happens when there really is
    // history to fill.
    let any_unfilled: bool = conn
        .query_row(
            "SELECT 1 FROM changesets WHERE generation IS NULL LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if any_unfilled {
        backfill_generation(conn)?;
        changed = true;
    }
    for col in [
        "ALTER TABLE objects ADD COLUMN group_id INTEGER",
        "ALTER TABLE objects ADD COLUMN offset INTEGER",
        "ALTER TABLE objects ADD COLUMN length INTEGER",
    ] {
        let name = col.split_whitespace().nth(5).unwrap_or("");
        if !obj_cols.iter().any(|c| c == name) {
            let _ = conn.execute(col, []);
            changed = true;
        }
    }
    let _ = ensure_column(conn, "changesets", "git_commit", "TEXT")?;
    // The timezone a git commit was written in. Without it an export cannot reproduce the commit id,
    // because git hashes the offset as part of the author line: a commit written at +0700 and the
    // same commit written at +0000 have different names. NULL means the offset is unknown, which is
    // every changeset created here rather than imported, and those are written as +0000.
    let _ = ensure_column(conn, "changesets", "tz", "TEXT")?;
    // A signature over the changeset's identity, and the public key it verifies against.
    let _ = ensure_column(conn, "changesets", "signature", "TEXT")?;
    let _ = ensure_column(conn, "changesets", "signer", "TEXT")?;
    // A signed tag stores what a changeset already does: the signature and the public key that
    // checks it. Both nullable, so an existing tag stays a tag and `--verify` can say it is
    // unsigned rather than the migration inventing a claim no key ever made.
    let _ = ensure_column(conn, "tags", "signature", "TEXT")?;
    let _ = ensure_column(conn, "tags", "signer", "TEXT")?;
    let _ = ensure_column(conn, "tags", "git_tag", "TEXT")?;
    if !columns_cached(conn, "changesets")?
        .iter()
        .any(|c| c == "parent2")
    {
        conn.execute_batch("ALTER TABLE changesets ADD COLUMN parent2 TEXT")?;
        invalidate_columns("changesets");
    }
    // A branch is unprotected by default, which is what every repository created before this is.
    let _ = ensure_column(conn, "branches", "protected", "INTEGER NOT NULL DEFAULT 0")?;
    // The mode a file carried when it was written: 100644, 100755 for an executable, 120000 for a
    // symlink. Without this column every file is a `100644` blob, so importing a repository that marks
    // a script executable and exporting it back gives git a script it will not run. The column is null
    // for every row written before it existed, and null means `100644`, which is what those rows are.
    // A subrepository has to say WHICH changeset introduced it, not only when.
    //
    // The importer records the subrepository while building the commit and creates the changeset id
    // after, so `created_at` is taken at a different moment than the changeset's and the two can land
    // in different seconds. Measured: 2 runs in 40 stamped the subrepository one second after the
    // changeset that introduced it, and `subrepos.created_at <= changeset.created_at` then left the
    // gitlink out of the exported tree - the tree held `.gitmodules` and the ordinary files, so the
    // export reported success and the submodule was simply gone. It read as a random failure because
    // the two clocks usually agree.
    // A cached hash carries no record of the rule that produced it, so a change to hashing silently
    // repoints every row. Measured: overwriting one row's hash while the file on disk stayed the same
    // made `status` report "modified" and trust the cache (`1 from the stat cache, 0 re-hashed`).
    //
    // Rows written before this column existed get 0, which load_cache refuses, so an old store
    // re-scans once instead of believing a claim it cannot attribute.
    let _ = ensure_column(
        conn,
        "worktree_cache",
        "cache_version",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    let _ = ensure_column(conn, "chunks", "compressed", "INTEGER NOT NULL DEFAULT 0")?;
    let _ = ensure_column(conn, "chunks", "delta_base", "TEXT")?;
    let _ = ensure_column(conn, "subrepos", "changeset_id", "TEXT")?;
    let _ = ensure_column(conn, "changeset_files", "mode", "TEXT")?;
    // Commit headers git wrote that the columns above do not hold, `gpgsig` above all. NULL for
    // every changeset made here and for every commit imported before this column existed, which is
    // exactly the set whose export has nothing extra to write.
    let _ = ensure_column(conn, "changesets", "git_extra", "TEXT")?;
    let _ = ensure_column(conn, "changesets", "git_committer", "TEXT")?;
    let _ = ensure_column(conn, "changesets", "git_message", "TEXT")?;
    // Before init_schema: on an old store the tables are still tables, and init_schema's INSTEAD OF
    // triggers are only legal on the views the upgrade creates. Every column the conversion reads
    // (`mode`) is added above this line.
    super::object_ids::upgrade(conn)?;
    super::object_ids::compact_changeset_files(conn)?;
    super::object_ids::upgrade_hash_prefix(conn)?;
    // Schema 19 adds the generation-leading index; schema 18 added the covering path index.
    // Drop the old definition before init_schema's IF NOT EXISTS, otherwise the name collision
    // would leave existing stores on the old plan forever.
    conn.execute_batch("DROP INDEX IF EXISTS idx_cf_path")?;
    init_schema(conn)?;
    // Stamped last: a database reaching this line has the full shape, so the next open can skip the
    // body. Writing it before init_schema would leave a database that claims the current shape while
    // missing the tables init_schema creates.
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    // Migration ran, so the caller has to re-read the schema it cached. The value was always true
    // here; `changed` tracked columns added along the way and nothing read it.
    let _ = changed;
    Ok(true)
}

pub fn table_columns(conn: &Connection, table: &str) -> ZResult<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
