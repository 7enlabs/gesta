//! Object ids: reference an object by an integer instead of repeating its 64-character name.
//!
//! `objects.hash` is the name, and it has to stay text for git interop and for sidecar file names.
//! Every table that points at an object repeated that 64-byte string: `file_versions`,
//! `changeset_files` (twice on a modified path), `branch_tree`. At 1,000 small files that was 224 KB
//! of names and 144 KB of indexes over them - most of what made the store 7x git.
//!
//! An integer is 8 bytes and its index is a fraction of the size. The tables keep their names and
//! columns for every reader: the real row lives in a `_bin` table with `hash_id`, and a view joins
//! `objects` back to the hex name. INSERT/UPDATE/DELETE triggers resolve the name to an id, so the
//! callers that write these tables did not change.
//!
//! A name with no object row is not discarded: a corrupted backup and a synthetic hash in a test both
//! need the string back. `dangling_names` holds those names and the reference stores their negative
//! id, so the view returns the name and `fsck` can still call it missing.

use rusqlite::Connection;

use crate::ZResult;

fn object_type(conn: &Connection, name: &str) -> ZResult<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE name = ?1",
            rusqlite::params![name],
            |r| r.get::<_, String>(0),
        )
        .optional()?)
}

fn column_type(conn: &Connection, table: &str, column: &str) -> ZResult<Option<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
    for row in rows {
        let (name, kind) = row?;
        if name == column {
            return Ok(Some(kind));
        }
    }
    Ok(None)
}

fn columns(conn: &Connection, table: &str) -> ZResult<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Convert a database to object ids. Returns whether anything changed.
pub fn upgrade(conn: &Connection) -> ZResult<bool> {
    conn.execute_batch("SAVEPOINT object_ids")?;
    let outcome = (|| -> ZResult<bool> {
        let mut changed = false;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS dangling_names (
                entry_id INTEGER PRIMARY KEY,
                hash     TEXT NOT NULL UNIQUE
            );
            CREATE TABLE IF NOT EXISTS object_tombstones (
                id   INTEGER PRIMARY KEY,
                hash TEXT NOT NULL
            );
            "#,
        )?;
        if !columns(conn, "objects")?.iter().any(|c| c == "id") {
            conn.execute_batch(
                r#"
                ALTER TABLE objects RENAME TO objects_old;
                CREATE TABLE objects (
                    id         INTEGER PRIMARY KEY,
                    hash       TEXT NOT NULL,
                    hash_prefix BLOB GENERATED ALWAYS AS (unhex(substr(hash, 1, 32))) VIRTUAL,
                    content    BLOB NOT NULL,
                    size       INTEGER NOT NULL,
                    compressed INTEGER NOT NULL DEFAULT 1,
                    created_at INTEGER NOT NULL,
                    group_id   INTEGER,
                    offset     INTEGER,
                    length     INTEGER,
                    sidecar    INTEGER NOT NULL DEFAULT 0,
                    base_id    INTEGER
                );
                CREATE UNIQUE INDEX idx_objects_hash_prefix ON objects(hash_prefix);
                INSERT INTO objects(hash, content, size, compressed, created_at, group_id, offset, length, sidecar)
                    SELECT hash, content, size, compressed, created_at, group_id, offset, length, sidecar
                    FROM objects_old;
                UPDATE objects
                   SET base_id = (SELECT b.id FROM objects b
                                   WHERE b.hash = (SELECT o.base_hash FROM objects_old o
                                                    WHERE o.hash = objects.hash));
                DROP TABLE objects_old;
                "#,
            )?;
            changed = true;
        }

        // The stat cache is disposable, and its hash changed from the 64-character name to 32 bytes.
        // Dropping it is cheaper than a copy and costs one re-scan; the values would be rejected by
        // the reader anyway.
        if columns(conn, "objects")?.iter().any(|c| c == "base_hash") {
            // `migrate` adds `base_id` before this runs, so only the old column is still there.
            if !columns(conn, "objects")?.iter().any(|c| c == "base_id") {
                conn.execute_batch("ALTER TABLE objects ADD COLUMN base_id INTEGER")?;
            }
            conn.execute_batch(
                r#"
                UPDATE objects AS o
                   SET base_id = (SELECT b.id FROM objects b WHERE b.hash = o.base_hash)
                 WHERE o.base_id IS NULL;
                ALTER TABLE objects DROP COLUMN base_hash;
                "#,
            )?;
            changed = true;
        }

        if object_type(conn, "worktree_cache")?.as_deref() == Some("table")
            && column_type(conn, "worktree_cache", "hash")?.as_deref() != Some("BLOB")
        {
            conn.execute_batch(
                r#"
                DROP TABLE worktree_cache;
                CREATE TABLE worktree_cache (
                    path          TEXT PRIMARY KEY,
                    mtime         INTEGER NOT NULL,
                    size          INTEGER NOT NULL,
                    hash          BLOB NOT NULL,
                    cache_version INTEGER NOT NULL DEFAULT 0
                ) WITHOUT ROWID;
                "#,
            )?;
            changed = true;
        }

        if object_type(conn, "file_versions")?.as_deref() == Some("table") {
            conn.execute_batch(
                r#"
                DROP INDEX IF EXISTS idx_fv_path;
                DROP INDEX IF EXISTS idx_fv_hash;
                DROP INDEX IF EXISTS idx_fv_path_version;
                INSERT OR IGNORE INTO dangling_names(hash)
                    SELECT DISTINCT hash FROM file_versions WHERE hash NOT IN (SELECT hash FROM objects);
                ALTER TABLE file_versions RENAME TO file_versions_old;
                CREATE TABLE file_versions_bin (
                    path         TEXT NOT NULL,
                    version      INTEGER NOT NULL,
                    hash_id      INTEGER NOT NULL,
                    changeset_id TEXT NOT NULL,
                    created_at   INTEGER NOT NULL,
                    PRIMARY KEY (path, version)
                );
                INSERT INTO file_versions_bin(path, version, hash_id, changeset_id, created_at)
                    SELECT fv.path, fv.version,
                           COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(fv.hash, 1, 32)) AND hash = fv.hash),
                                    -(SELECT entry_id FROM dangling_names WHERE hash = fv.hash)),
                           fv.changeset_id, fv.created_at
                    FROM file_versions_old fv;
                DROP TABLE file_versions_old;
                CREATE INDEX idx_fv_hash ON file_versions_bin(hash_id);
                CREATE VIEW file_versions AS
                    SELECT fv.rowid AS rowid, fv.path AS path, fv.version AS version,
                           COALESCE(o.hash, t.hash, d.hash) AS hash, fv.changeset_id AS changeset_id,
                           fv.created_at AS created_at
                    FROM file_versions_bin fv
                    LEFT JOIN objects o ON o.id = fv.hash_id
                    LEFT JOIN object_tombstones t ON t.id = fv.hash_id
                    LEFT JOIN dangling_names d ON d.entry_id = -fv.hash_id;
                CREATE TRIGGER file_versions_insert INSTEAD OF INSERT ON file_versions BEGIN
                    INSERT INTO dangling_names(hash)
                        SELECT NEW.hash WHERE NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash)
                        ON CONFLICT(hash) DO NOTHING;
                    INSERT OR REPLACE INTO file_versions_bin(path, version, hash_id, changeset_id, created_at)
                    VALUES (NEW.path, NEW.version,
                            COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash),
                                     -(SELECT entry_id FROM dangling_names WHERE hash = NEW.hash)),
                            NEW.changeset_id, NEW.created_at);
                END;
                CREATE TRIGGER file_versions_delete INSTEAD OF DELETE ON file_versions BEGIN
                    DELETE FROM file_versions_bin WHERE path = OLD.path AND version = OLD.version;
                END;
                CREATE TRIGGER file_versions_update INSTEAD OF UPDATE ON file_versions BEGIN
                    INSERT INTO dangling_names(hash)
                        SELECT NEW.hash WHERE NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash)
                        ON CONFLICT(hash) DO NOTHING;
                    UPDATE file_versions_bin
                       SET hash_id = COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash),
                                              -(SELECT entry_id FROM dangling_names WHERE hash = NEW.hash)),
                           changeset_id = NEW.changeset_id, created_at = NEW.created_at
                     WHERE path = OLD.path AND version = OLD.version;
                END;
                "#,
            )?;
            changed = true;
        }

        if object_type(conn, "changeset_files")?.as_deref() == Some("table") {
            let has_mode = columns(conn, "changeset_files")?
                .iter()
                .any(|c| c == "mode");
            let mode_select = if has_mode { "cf.mode" } else { "NULL" };
            conn.execute_batch(&format!(
                r#"
                DROP INDEX IF EXISTS idx_cf_changeset;
                DROP INDEX IF EXISTS idx_cf_path;
                DROP INDEX IF EXISTS idx_cf_new;
                DROP INDEX IF EXISTS idx_cf_old;
                INSERT OR IGNORE INTO dangling_names(hash)
                    SELECT DISTINCT old_hash FROM changeset_files
                     WHERE old_hash IS NOT NULL AND old_hash NOT IN (SELECT hash FROM objects);
                INSERT OR IGNORE INTO dangling_names(hash)
                    SELECT DISTINCT new_hash FROM changeset_files
                     WHERE new_hash IS NOT NULL AND new_hash NOT IN (SELECT hash FROM objects);
                ALTER TABLE changeset_files RENAME TO changeset_files_old;
                CREATE TABLE changeset_files_bin (
                    rowid        INTEGER PRIMARY KEY,
                    changeset_id TEXT NOT NULL,
                    path         TEXT NOT NULL,
                    old_id       INTEGER,
                    new_id       INTEGER,
                    mode         TEXT
                );
                INSERT INTO changeset_files_bin(changeset_id, path, old_id, new_id, mode)
                    SELECT cf.changeset_id, cf.path,
                           CASE WHEN cf.old_hash IS NULL THEN NULL ELSE
                             COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(cf.old_hash, 1, 32)) AND hash = cf.old_hash),
                                      -(SELECT entry_id FROM dangling_names WHERE hash = cf.old_hash)) END,
                           CASE WHEN cf.new_hash IS NULL THEN NULL ELSE
                             COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(cf.new_hash, 1, 32)) AND hash = cf.new_hash),
                                      -(SELECT entry_id FROM dangling_names WHERE hash = cf.new_hash)) END,
                           CASE WHEN {mode_select} = '100644' THEN NULL ELSE {mode_select} END
                    FROM changeset_files_old cf;
                DROP TABLE changeset_files_old;
                CREATE INDEX idx_cf_path ON changeset_files_bin(path, changeset_id);
                CREATE INDEX idx_cf_new ON changeset_files_bin(new_id);
                CREATE INDEX idx_cf_old ON changeset_files_bin(old_id) WHERE old_id IS NOT NULL;
                CREATE INDEX idx_cf_changeset ON changeset_files_bin(changeset_id, path);
                CREATE VIEW changeset_files AS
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
                CREATE TRIGGER changeset_files_insert INSTEAD OF INSERT ON changeset_files BEGIN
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
                CREATE TRIGGER changeset_files_delete INSTEAD OF DELETE ON changeset_files BEGIN
                    DELETE FROM changeset_files_bin
                     WHERE changeset_id = OLD.changeset_id AND path = OLD.path;
                END;
                CREATE TRIGGER changeset_files_update INSTEAD OF UPDATE ON changeset_files BEGIN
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
                           mode = CASE WHEN NEW.mode = '100644' THEN NULL ELSE NEW.mode END
                     WHERE changeset_id = OLD.changeset_id AND path = OLD.path;
                END;
                "#,
                mode_select = mode_select
            ))?;
            changed = true;
        }

        if object_type(conn, "branch_tree")?.as_deref() == Some("table") {
            conn.execute_batch(
                r#"
                INSERT OR IGNORE INTO dangling_names(hash)
                    SELECT DISTINCT hash FROM branch_tree WHERE hash NOT IN (SELECT hash FROM objects);
                ALTER TABLE branch_tree RENAME TO branch_tree_old;
                CREATE TABLE branch_tree_bin (
                    branch   TEXT NOT NULL,
                    path     TEXT NOT NULL,
                    hash_id  INTEGER NOT NULL,
                    PRIMARY KEY (branch, path)
                ) WITHOUT ROWID;
                INSERT INTO branch_tree_bin(branch, path, hash_id)
                    SELECT bt.branch, bt.path,
                           COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(bt.hash, 1, 32)) AND hash = bt.hash),
                                    -(SELECT entry_id FROM dangling_names WHERE hash = bt.hash))
                    FROM branch_tree_old bt;
                DROP TABLE branch_tree_old;
                CREATE VIEW branch_tree AS
                    SELECT bt.branch AS branch, bt.path AS path,
                           COALESCE(o.hash, t.hash, d.hash) AS hash
                    FROM branch_tree_bin bt
                    LEFT JOIN objects o ON o.id = bt.hash_id
                    LEFT JOIN object_tombstones t ON t.id = bt.hash_id
                    LEFT JOIN dangling_names d ON d.entry_id = -bt.hash_id;
                CREATE TRIGGER branch_tree_insert INSTEAD OF INSERT ON branch_tree BEGIN
                    INSERT INTO dangling_names(hash)
                        SELECT NEW.hash WHERE NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash)
                        ON CONFLICT(hash) DO NOTHING;
                    INSERT OR REPLACE INTO branch_tree_bin(branch, path, hash_id)
                    VALUES (NEW.branch, NEW.path,
                            COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash),
                                     -(SELECT entry_id FROM dangling_names WHERE hash = NEW.hash)));
                END;
                CREATE TRIGGER branch_tree_delete INSTEAD OF DELETE ON branch_tree BEGIN
                    DELETE FROM branch_tree_bin WHERE branch = OLD.branch AND path = OLD.path;
                END;
                CREATE TRIGGER branch_tree_update INSTEAD OF UPDATE ON branch_tree BEGIN
                    INSERT INTO dangling_names(hash)
                        SELECT NEW.hash WHERE NOT EXISTS (SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash)
                        ON CONFLICT(hash) DO NOTHING;
                    UPDATE branch_tree_bin
                       SET hash_id = COALESCE((SELECT id FROM objects WHERE hash_prefix = unhex(substr(NEW.hash, 1, 32)) AND hash = NEW.hash),
                                              -(SELECT entry_id FROM dangling_names WHERE hash = NEW.hash))
                     WHERE branch = OLD.branch AND path = OLD.path;
                END;
                "#,
            )?;
            changed = true;
        }
        conn.execute_batch(
            r#"
            CREATE TRIGGER IF NOT EXISTS objects_tombstone AFTER DELETE ON objects BEGIN
                INSERT OR REPLACE INTO object_tombstones(id, hash)
                SELECT OLD.id, OLD.hash
                 WHERE EXISTS (SELECT 1 FROM file_versions_bin WHERE hash_id = OLD.id)
                    OR EXISTS (SELECT 1 FROM changeset_files_bin WHERE old_id = OLD.id OR new_id = OLD.id)
                    OR EXISTS (SELECT 1 FROM branch_tree_bin WHERE hash_id = OLD.id);
            END;
            "#,
        )?;
        Ok(changed)
    })();
    match outcome {
        Ok(changed) => {
            conn.execute_batch("RELEASE object_ids")?;
            Ok(changed)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO object_ids");
            let _ = conn.execute_batch("RELEASE object_ids");
            Err(e)
        }
    }
}

/// Remove the `UNIQUE (changeset_id, path)` autoindex from a store that has it.
///
/// The write path is an INSTEAD OF trigger on the `changeset_files` view. That trigger can delete
/// the previous row for the pair before inserting, so the uniqueness rule does not need a second
/// B-tree. At 1,000 files the autoindex was 69 KB, 7% of the database; at a monorepo size it is one
/// full path string per changed file per changeset, repeated.
///
/// A direct INSERT into `changeset_files_bin` outside the view can now create a duplicate. Nothing
/// in the binary does that, and the table is private; the view is the write contract.
pub fn compact_changeset_files(conn: &Connection) -> ZResult<bool> {
    use rusqlite::OptionalExtension;
    if object_type(conn, "changeset_files_bin")?.as_deref() != Some("table") {
        return Ok(false);
    }
    let autoindex: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'index' AND tbl_name = 'changeset_files_bin'
             AND sql IS NULL LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !autoindex {
        return Ok(false);
    }
    conn.execute_batch("SAVEPOINT compact_changeset_files")?;
    let outcome = (|| -> ZResult<()> {
        conn.execute_batch(
            r#"
            DROP VIEW IF EXISTS changeset_files;
            DROP TRIGGER IF EXISTS changeset_files_insert;
            DROP TRIGGER IF EXISTS changeset_files_delete;
            DROP TRIGGER IF EXISTS changeset_files_update;
            ALTER TABLE changeset_files_bin RENAME TO changeset_files_old;
            CREATE TABLE changeset_files_bin (
                rowid        INTEGER PRIMARY KEY,
                changeset_id TEXT NOT NULL,
                path         TEXT NOT NULL,
                old_id       INTEGER,
                new_id       INTEGER,
                mode         TEXT
            );
            INSERT INTO changeset_files_bin(changeset_id, path, old_id, new_id, mode)
                SELECT changeset_id, path, old_id, new_id, mode FROM changeset_files_old;
            DROP TABLE changeset_files_old;
            CREATE INDEX idx_cf_path ON changeset_files_bin(path, changeset_id);
            CREATE INDEX idx_cf_new ON changeset_files_bin(new_id);
            CREATE INDEX idx_cf_old ON changeset_files_bin(old_id) WHERE old_id IS NOT NULL;
            CREATE INDEX idx_cf_changeset ON changeset_files_bin(changeset_id, path);
            CREATE VIEW changeset_files AS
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
            CREATE TRIGGER changeset_files_insert INSTEAD OF INSERT ON changeset_files BEGIN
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
            CREATE TRIGGER changeset_files_delete INSTEAD OF DELETE ON changeset_files BEGIN
                DELETE FROM changeset_files_bin WHERE changeset_id = OLD.changeset_id AND path = OLD.path;
            END;
            CREATE TRIGGER changeset_files_update INSTEAD OF UPDATE ON changeset_files BEGIN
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
            "#,
        )?;
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            conn.execute_batch("RELEASE compact_changeset_files")?;
            Ok(true)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO compact_changeset_files");
            let _ = conn.execute_batch("RELEASE compact_changeset_files");
            Err(e)
        }
    }
}

/// Replace the 64-character unique index on `objects.hash` with a 16-byte prefix index.
///
/// The full name stays in the row and every lookup checks it; the index only narrows the search.
/// SQLite cannot drop a UNIQUE constraint's autoindex, so this rebuilds the table once. The views
/// and triggers that name `objects` are dropped here and recreated by `init_schema` immediately
/// after the migration; leaving them in place would make the table rename rewrite their SQL.
pub fn upgrade_hash_prefix(conn: &Connection) -> ZResult<bool> {
    use rusqlite::OptionalExtension;
    if object_type(conn, "objects")?.as_deref() != Some("table") {
        return Ok(false);
    }
    // `PRAGMA table_info` omits generated columns, so ask the stored CREATE TABLE text.
    let has_prefix: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'objects'
             AND sql LIKE '%hash_prefix%' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if has_prefix {
        return Ok(false);
    }
    conn.execute_batch("SAVEPOINT upgrade_hash_prefix")?;
    let outcome = (|| -> ZResult<()> {
        conn.execute_batch(
            r#"
            DROP TRIGGER IF EXISTS objects_tombstone;
            DROP VIEW IF EXISTS file_versions;
            DROP VIEW IF EXISTS changeset_files;
            DROP VIEW IF EXISTS branch_tree;
            DROP TRIGGER IF EXISTS file_versions_insert;
            DROP TRIGGER IF EXISTS file_versions_delete;
            DROP TRIGGER IF EXISTS file_versions_update;
            DROP TRIGGER IF EXISTS changeset_files_insert;
            DROP TRIGGER IF EXISTS changeset_files_delete;
            DROP TRIGGER IF EXISTS changeset_files_update;
            DROP TRIGGER IF EXISTS branch_tree_insert;
            DROP TRIGGER IF EXISTS branch_tree_delete;
            DROP TRIGGER IF EXISTS branch_tree_update;
            ALTER TABLE objects RENAME TO objects_old;
            CREATE TABLE objects (
                id          INTEGER PRIMARY KEY,
                hash        TEXT NOT NULL,
                hash_prefix BLOB GENERATED ALWAYS AS (unhex(substr(hash, 1, 32))) VIRTUAL,
                content     BLOB NOT NULL,
                size        INTEGER NOT NULL,
                compressed  INTEGER NOT NULL DEFAULT 1,
                created_at  INTEGER NOT NULL,
                group_id    INTEGER,
                offset      INTEGER,
                length      INTEGER,
                sidecar     INTEGER NOT NULL DEFAULT 0,
                base_id     INTEGER
            );
            INSERT INTO objects(id, hash, content, size, compressed, created_at, group_id, offset, length, sidecar, base_id)
                SELECT id, hash, content, size, compressed, created_at, group_id, offset, length, sidecar, base_id
                FROM objects_old;
            DROP TABLE objects_old;
            CREATE UNIQUE INDEX idx_objects_hash_prefix ON objects(hash_prefix);
            "#,
        )?;
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            conn.execute_batch("RELEASE upgrade_hash_prefix")?;
            Ok(true)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO upgrade_hash_prefix");
            let _ = conn.execute_batch("RELEASE upgrade_hash_prefix");
            Err(e)
        }
    }
}
