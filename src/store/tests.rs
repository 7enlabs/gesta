//! The tests for this module, kept beside the code rather than under it.

use super::*;
// The object store moved to a sibling module (#379). `store` re-exports it, so `super::*`
// already brings `delta_depth` and the rest into scope; naming the module again is redundant.

/// Every source file in this tier, for the check that reads them.
///
/// Spelled out because `include_str!` is the only way to read a file at compile time and it takes a
/// literal path. Adding a module here means adding a line, and forgetting to means the new file is
/// the one that gets the cycle - which is why the test also checks the count against the declarations
/// in mod.rs.
///
/// A lookup from path to changesets uses the path-leading covering index, not table rows.
#[test]
fn path_history_lookup_uses_the_covering_path_changeset_index() {
    let conn = mem_db();
    let query = "SELECT changeset_id FROM changeset_files_bin WHERE path = ?1 GROUP BY changeset_id ORDER BY MAX(rowid) DESC";
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
        .unwrap()
        .query_map(["src/lib.rs"], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let joined = plan.join(" | ");
    assert!(joined.contains("idx_cf_path"), "plan: {joined}");
    assert!(
        !joined.contains("SCAN changeset_files_bin"),
        "plan: {joined}"
    );
}

#[test]
fn generation_created_at_index_exists_on_fresh_stores() {
    let conn = mem_db();
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_cs_generation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        sql.contains("(generation, created_at)"),
        "index definition: {sql}"
    );
}

#[test]
fn a_store_from_schema_18_gains_the_generation_created_at_index() {
    let dir = std::env::temp_dir().join(format!("gesta-generation-index-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let conn = open_db(&dir).unwrap();
    init_schema(&conn).unwrap();
    conn.execute_batch("DROP INDEX idx_cs_generation;").unwrap();
    conn.pragma_update(None, "user_version", 18i64).unwrap();
    assert!(migrate(&conn).unwrap(), "schema 18 must migrate");
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_cs_generation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        sql.contains("(generation, created_at)"),
        "migrated index definition: {sql}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_store_from_schema_17_gains_the_path_history_index() {
    let dir = std::env::temp_dir().join(format!("gesta-path-history-index-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let conn = open_db(&dir).unwrap();
    init_schema(&conn).unwrap();
    conn.execute_batch("DROP INDEX idx_cf_path;").unwrap();
    conn.pragma_update(None, "user_version", 17i64).unwrap();
    assert!(migrate(&conn).unwrap(), "schema 17 must migrate");
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_cf_path'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        sql.contains("(path, changeset_id)"),
        "migrated index definition: {sql}"
    );
    // Re-opening an already stamped v18 store must preserve the covering definition, not
    // recreate or replace it with the old path-only index.
    assert!(
        !migrate(&conn).unwrap(),
        "a second open must not rerun migration"
    );
    let sql_after: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_cf_path'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        sql_after.contains("(path, changeset_id)"),
        "index after reopen: {sql_after}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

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
fn integrity_problems_reports_a_broken_operation_log() {
    // After `ops::prune` landed (#886), the log has bookkeeping that nothing verified: a `parent_op`
    // pointing at a pruned row, and a `ops.floor` that disagrees with the rows still stored. Both
    // are silent at read time - `undo` walks the chain and `gesta ops` filters by the floor - so the
    // only place to catch them is here, where `verify-backup` already looks.
    let conn = mem_db();
    for i in 0..3 {
        conn.execute(
            "INSERT INTO operations(parent_op, kind, target, detail, snapshot, created_at)
             VALUES(NULL, 'commit', NULL, NULL, ?1, ?2)",
            params![format!("v{i}"), i as i64],
        )
        .unwrap();
    }

    // Positive control: a log with no floor and no parent pointers is not a problem.
    let clean = integrity_problems(&conn, None).unwrap();
    assert!(
        !clean.iter().any(|p| p.contains("operation log")),
        "an untouched log must not be reported: {clean:?}"
    );

    // A parent that is not there. This is the shape `prune` would leave if it forgot to re-root the
    // oldest survivor.
    conn.execute("UPDATE operations SET parent_op = 999999 WHERE id = 3", [])
        .unwrap();
    let dangling = integrity_problems(&conn, None).unwrap();
    assert!(
        dangling
            .iter()
            .any(|p| p.contains("BROKEN operation log") && p.contains("parent_op")),
        "a dangling parent_op must be reported: {dangling:?}"
    );
    conn.execute("UPDATE operations SET parent_op = NULL WHERE id = 3", [])
        .unwrap();

    // A floor above the oldest surviving row claims history is gone that is still on disk.
    conn.execute(
        "INSERT OR REPLACE INTO repo_state(key, value) VALUES('ops.floor', '9999')",
        [],
    )
    .unwrap();
    let past_data = integrity_problems(&conn, None).unwrap();
    assert!(
        past_data.iter().any(|p| p.contains("ops.floor is 9999")),
        "a floor past the data must be reported: {past_data:?}"
    );

    // And a floor that is not a number at all.
    conn.execute(
        "UPDATE repo_state SET value = 'abc' WHERE key = 'ops.floor'",
        [],
    )
    .unwrap();
    let unparsable = integrity_problems(&conn, None).unwrap();
    assert!(
        unparsable.iter().any(|p| p.contains("not a number")),
        "an unparsable floor must be reported: {unparsable:?}"
    );

    // A correct floor is accepted: the check must not fire on the state `gc` actually produces.
    conn.execute(
        "UPDATE repo_state SET value = '0' WHERE key = 'ops.floor'",
        [],
    )
    .unwrap();
    let after = integrity_problems(&conn, None).unwrap();
    assert!(
        !after.iter().any(|p| p.contains("operation log")),
        "a floor below the oldest row is correct and must not be reported: {after:?}"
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

    // The payload is in the object's own row now; the failure point is the insert whose
    // `base_hash` makes it a delta, not a row in a second table.
    conn.execute_batch(
        "CREATE TRIGGER fail_delta BEFORE INSERT ON objects WHEN NEW.base_id IS NOT NULL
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

    let stored = put_object_from_file_against(&conn, &p, &hash, body.len() as u64, None).unwrap();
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
        Some(0),
        "a 5 MB body was still marked sidecar after large bodies moved to chunks"
    );
    assert!(
        object_is_chunked(&conn, &hash),
        "a 5 MB body must be stored as chunks, or a small edit stores it whole again"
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
            if line.contains(upward) && !line.contains(fixture) && !line.contains(test_readback) {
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

#[test]
fn vacuum_grows_the_page_size_of_a_store_that_outgrew_the_small_page_trade() {
    // 512-byte pages keep an empty store at 15 KB, which is the right trade until the store is
    // large: at 100,000 files the same data is 55 MB at 512 and 46 MB at 4096, and a scan that
    // reads a row per file fetches eight times fewer pages. The rewrite `gc` already asks for is
    // where the change costs nothing extra, so this test holds `vacuum` to making it.
    let (conn, root) = gc_disk_repo("pagesize-grow");
    conn.execute_batch("CREATE TABLE filler (n INTEGER PRIMARY KEY, body BLOB NOT NULL);")
        .unwrap();
    let body = vec![7u8; 4096];
    {
        let mut st = conn
            .prepare("INSERT INTO filler(n, body) VALUES(?1, ?2)")
            .unwrap();
        for n in 0..3000 {
            st.execute(rusqlite::params![n, &body[..]]).unwrap();
        }
    }
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    assert_eq!(page_size, 512, "open_db still starts a store at 512");
    assert!(
        page_size * page_count > GROWN_ABOVE_BYTES,
        "the fixture has to be past the threshold: {page_size} x {page_count}"
    );

    vacuum(&conn).unwrap();

    let after: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        after, 4096,
        "a store past the threshold is rewritten at 4096"
    );
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM filler", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 3000, "the rewrite keeps every row");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn vacuum_leaves_a_small_store_at_the_small_page_size() {
    // The threshold is there so an ordinary repository keeps paying 15 KB rather than 120 KB for
    // thirty mostly empty tables. A vacuum on a small store must not quietly change that.
    let (conn, root) = gc_disk_repo("pagesize-small");
    conn.execute_batch(
        "CREATE TABLE filler (n INTEGER PRIMARY KEY, body BLOB NOT NULL);
         INSERT INTO filler(n, body) VALUES (1, x'0102');",
    )
    .unwrap();

    vacuum(&conn).unwrap();

    let after: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after, 512, "a small store keeps its small pages");
    let _ = std::fs::remove_dir_all(&root);
}

fn gc_disk_repo(label: &str) -> (Connection, PathBuf) {
    let root = std::env::temp_dir().join(format!("gesta-gc-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    let conn = open_db(&root).unwrap();
    init_schema(&conn).unwrap();
    (conn, root)
}

/// A legacy sidecar object, written the way stores did before large bodies were chunked.
///
/// The sidecar layout still has to be read, collected and backed up: existing stores hold these rows.
/// Fixtures that exercise that path build the row here rather than through `put_object_bytes`, which
/// now chunks a large body instead of writing a file beside the database.
fn put_legacy_sidecar(conn: &Connection, root: &std::path::Path, body: &[u8]) -> String {
    let hash = hash_bytes(body);
    sidecar::write(root, &hash, body).unwrap();
    conn.execute(
        "INSERT INTO objects(hash, content, size, compressed, created_at, sidecar)
         VALUES(?1, x'', ?2, 0, CAST(strftime('%s','now') AS INTEGER), 1)",
        params![hash, body.len() as i64],
    )
    .unwrap();
    hash
}

#[test]
fn a_chunked_object_compresses_its_chunks_and_still_reads_back() {
    // Chunks used to be stored exactly as they arrived, so a 5 MB text file cost 5 MB inside the
    // database even when zlib would have made it a tenth of that. The chunk's name is the hash of
    // the uncompressed bytes, so compressing the stored form cannot change dedup.
    let conn = mem_db();
    let body: Vec<u8> = b"the same line of text, again and again\n"
        .repeat(20_000)
        .to_vec();
    assert!(
        body.len() > 64 * 1024,
        "the fixture must cross the chunk threshold"
    );
    let hash = put_object_bytes(&conn, &body).unwrap();
    assert!(
        object_is_chunked(&conn, &hash),
        "the fixture must be stored as chunks"
    );

    let (stored, original): (i64, i64) = conn
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(c.chunk_data)), 0), COALESCE(SUM(c.chunk_size), 0)
             FROM file_chunks fc JOIN chunks c ON c.chunk_hash = fc.chunk_hash
             WHERE fc.object_hash = ?1",
            params![hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        original as usize,
        body.len(),
        "chunk sizes must add up to the body"
    );
    assert!(
        stored * 4 < original,
        "compressible chunks must be stored compressed: {} stored for {} bytes",
        stored,
        original
    );
    assert_eq!(
        get_object_bytes(&conn, &hash).unwrap(),
        body,
        "compressed chunks must decompress to the original body"
    );
}

#[test]
fn a_chunked_object_has_an_empty_row_and_an_empty_object_has_no_chunks() {
    // get_object_bytes skips the file_chunks lookup unless the objects row is empty. That is only
    // sound while every chunked object is stored with an empty row and an empty body has no chunks.
    let conn = mem_db();
    let body: Vec<u8> = (0..(200 * 1024)).map(|i| (i * 17 + 3) as u8).collect();
    let hash = put_object_bytes(&conn, &body).unwrap();
    assert!(object_is_chunked(&conn, &hash));
    let row: Vec<u8> = conn
        .query_row(
            "SELECT content FROM objects WHERE hash = ?1",
            params![hash],
            |r| r.get(0),
        )
        .unwrap();
    assert!(row.is_empty(), "a chunked object must keep its row empty");
    assert_eq!(get_object_bytes(&conn, &hash).unwrap(), body);

    let empty = put_object_bytes(&conn, b"").unwrap();
    assert!(!object_is_chunked(&conn, &empty));
    assert_eq!(get_object_bytes(&conn, &empty).unwrap(), Vec::<u8>::new());
}

#[test]
fn a_chunked_object_keeps_its_chunks_in_files_beside_the_database() {
    // The bytes used to live in `chunks.chunk_data`, which made a local clone copy them again with
    // the database: a 64 MB binary came out as 136 MB. A file per chunk is what a hardlink can share.
    let (conn, root) = gc_disk_repo("chunk-files");
    let body: Vec<u8> = (0..(400 * 1024)).map(|i| (i * 37 + 11) as u8).collect();
    let hash = put_object_bytes(&conn, &body).unwrap();
    assert!(
        object_is_chunked(&conn, &hash),
        "the fixture must be chunked"
    );

    let in_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE LENGTH(chunk_data) > 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(in_rows, 0, "chunk bytes must not be in the rows");
    let files = walk_files(&crate::store::chunks::dir(&root));
    assert!(!files.is_empty(), "no chunk files were written");
    assert_eq!(get_object_bytes(&conn, &hash).unwrap(), body);

    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
}

fn walk_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn gc_reclaims_dead_sidecars_and_preserves_live_bytes() {
    let (conn, root) = gc_disk_repo("sidecars");
    let live = vec![7; sidecar::INLINE_LIMIT];
    let dead = vec![9; sidecar::INLINE_LIMIT];
    let kept = put_legacy_sidecar(&conn, &root, &live);
    let removed = put_legacy_sidecar(&conn, &root, &dead);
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
    let hash = put_legacy_sidecar(&conn, &root, &vec![3; sidecar::INLINE_LIMIT]);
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
    let hash = put_legacy_sidecar(&conn, &root, &body);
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
fn whole_object_batch_matches_single_object_store() {
    let conn = mem_db();
    let items: Vec<String> = (0..150)
        .map(|i| format!("file {i}\n{}", "shared body line\n".repeat(40)))
        .collect();
    put_objects_whole_batch(&conn, &items).unwrap();
    for item in &items {
        assert_eq!(get_object(&conn, &hash_content(item)).unwrap(), *item);
    }
    put_objects_whole_batch(&conn, &items).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        n,
        items.len() as i64,
        "repeating the batch must deduplicate"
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
fn deleting_a_path_drops_the_blob_and_the_next_scan_rebuilds_it() {
    // A blob that outlives the rows it summarised makes `known.len()` a number no tree has, so every
    // later scan calls the cache stale and the blob is never rebuilt: the packed path quietly stops
    // being used after the first deletion. The rows and the blob must leave in one step.
    let (conn, root) = gc_disk_repo("pack-prune");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    for i in 0..520 {
        let p = root.join(format!("f{i:04}.txt"));
        std::fs::write(&p, format!("v{i}\n")).unwrap();
        // Older than the racy window, or every row is untrusted and no blob is ever written.
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let rules = crate::store::walk::IgnoreRules::new(Vec::new());
    let attrs = crate::support::attributes::Rules::load(&root);
    let scan =
        || crate::store::cache::scan_with_cache_opts(&conn, &root, &rules, &attrs, false).unwrap();
    let blob = || -> Option<(i64, i64)> {
        conn.query_row("SELECT count, LENGTH(bytes) FROM cache_pack", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .ok()
    };

    assert_eq!(
        scan().cached,
        0,
        "the first scan has nothing to answer from"
    );
    let second = scan();
    assert_eq!(second.cached, 520, "the second scan answers from the rows");
    assert_eq!(blob().map(|b| b.0), Some(520), "and leaves a blob behind");

    for i in 0..3 {
        std::fs::remove_file(root.join(format!("f{i:04}.txt"))).unwrap();
    }
    let after_delete = scan();
    assert_eq!(after_delete.files.len(), 517);
    assert_eq!(after_delete.cached, 517, "the remaining rows are still hit");
    assert_eq!(
        blob(),
        None,
        "the blob named paths that are gone, so it leaves with the rows"
    );

    let rebuilt = scan();
    assert_eq!(rebuilt.cached, 517);
    assert_eq!(
        blob().map(|b| b.0),
        Some(517),
        "the scan that found the table whole rebuilds the blob from it"
    );

    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_dirty_scan_updates_only_the_paths_it_was_given() {
    // The fast path a running watcher enables: the cache is the tree, the journal is what changed.
    // A deleted path must leave the cache with its children, or the next full scan would resurrect it.
    let (conn, root) = gc_disk_repo("dirty-scan");
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    std::fs::write(root.join("b.txt"), "two\n").unwrap();
    std::fs::write(root.join("c.txt"), "three\n").unwrap();
    let rules = crate::store::walk::IgnoreRules::new(Vec::new());
    let attrs = crate::support::attributes::Rules::load(&root);

    let first =
        crate::store::cache::scan_with_cache_opts(&conn, &root, &rules, &attrs, false).unwrap();
    assert_eq!(first.files.len(), 3);

    std::fs::write(root.join("a.txt"), "one changed\n").unwrap();
    std::fs::remove_file(root.join("b.txt")).unwrap();
    std::fs::write(root.join("d.txt"), "four\n").unwrap();

    let dirty = [
        "a.txt".to_string(),
        "b.txt".to_string(),
        "d.txt".to_string(),
    ];
    let scan = crate::store::cache::scan_with_dirty(&conn, &root, &rules, &attrs, &dirty)
        .unwrap()
        .expect("a file-only batch must not need the full walk");
    let paths: Vec<&str> = scan.files.iter().map(|f| f.rel.as_str()).collect();
    assert_eq!(paths, vec!["a.txt", "c.txt", "d.txt"]);
    assert_eq!(scan.rehashed, 2, "a.txt and d.txt were re-hashed");

    let cached: i64 = conn
        .query_row("SELECT COUNT(*) FROM worktree_cache", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cached, 3, "b.txt must leave the cache");
    let a = scan.files.iter().find(|f| f.rel == "a.txt").unwrap();
    assert_eq!(a.hash, crate::store::hash_content("one changed\n"));

    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_packed_dirty_scan_patches_without_rewriting_the_base() {
    // A packed cache plus a watcher journal must not expand 100,000 rows or drop the base blob on
    // the first edit: touched paths go to `cache_patch`, the clean path merges base and patch,
    // directory events mask disappeared children, and a full scan converges back to an empty patch.
    let (conn, root) = gc_disk_repo("dirty-packed");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    std::fs::create_dir_all(root.join("sub")).unwrap();
    for i in 0..520 {
        let name = if i < 3 {
            format!("sub/f{i}.txt")
        } else {
            format!("f{i:04}.txt")
        };
        let p = root.join(&name);
        std::fs::write(&p, format!("v{i}\n")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let rules = crate::store::walk::IgnoreRules::new(Vec::new());
    let attrs = crate::support::attributes::Rules::load(&root);
    let scan =
        || crate::store::cache::scan_with_cache_opts(&conn, &root, &rules, &attrs, false).unwrap();
    let _ = scan();
    let second = scan();
    assert_eq!(second.cached, 520);
    assert_eq!(scan().cached, 520, "the packed base answers a clean scan");

    let age = |p: &std::path::Path| {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    };
    std::fs::write(root.join("f0005.txt"), "changed\n").unwrap();
    age(&root.join("f0005.txt"));
    std::fs::remove_file(root.join("f0006.txt")).unwrap();
    std::fs::write(root.join("new.txt"), "new\n").unwrap();
    age(&root.join("new.txt"));
    let dirty = [
        "f0005.txt".to_string(),
        "f0006.txt".to_string(),
        "new.txt".to_string(),
    ];
    let patched = crate::store::cache::scan_with_dirty(&conn, &root, &rules, &attrs, &dirty)
        .unwrap()
        .expect("the packed base plus patch answers a file batch");
    assert_eq!(patched.files.len(), 520);
    assert_eq!(patched.rehashed, 2);
    assert_eq!(patched.cached, 518);
    let paths: Vec<&str> = patched.files.iter().map(|f| f.rel.as_str()).collect();
    assert!(paths.binary_search(&"f0005.txt").is_ok());
    assert!(paths.binary_search(&"f0006.txt").is_err());
    assert!(paths.binary_search(&"new.txt").is_ok());
    let f5 = patched.files.iter().find(|f| f.rel == "f0005.txt").unwrap();
    assert_eq!(f5.hash, crate::store::hash_content("changed\n"));

    let pack: i64 = conn
        .query_row("SELECT count FROM cache_pack", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pack, 520, "the base blob survives the dirty scan");
    let base_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM worktree_cache", [], |r| r.get(0))
        .unwrap();
    assert_eq!(base_rows, 520, "base rows are not rewritten per edit");
    let (patch_rows, tombstones): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(deleted), 0) FROM cache_patch",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(patch_rows, 3);
    assert_eq!(tombstones, 1);

    let clean = crate::store::cache::scan_with_dirty(&conn, &root, &rules, &attrs, &[])
        .unwrap()
        .expect("a clean journal still reads the packed base");
    assert_eq!(clean.files.len(), 520);
    assert_eq!(clean.rehashed, 0);
    assert_eq!(clean.cached, 520);
    assert_eq!(
        clean
            .files
            .iter()
            .find(|f| f.rel == "f0005.txt")
            .unwrap()
            .hash,
        crate::store::hash_content("changed\n")
    );
    assert!(clean.files.iter().all(|f| f.rel != "f0006.txt"));
    assert!(clean.files.iter().any(|f| f.rel == "new.txt"));

    std::fs::remove_file(root.join("sub/f0.txt")).unwrap();
    std::fs::write(root.join("sub/new.txt"), "sub new\n").unwrap();
    age(&root.join("sub/new.txt"));
    let dir_scan =
        crate::store::cache::scan_with_dirty(&conn, &root, &rules, &attrs, &["sub".to_string()])
            .unwrap()
            .expect("a directory event rescans only its subtree");
    assert_eq!(dir_scan.files.len(), 520);
    assert_eq!(dir_scan.rehashed, 1);
    assert_eq!(dir_scan.cached, 519);
    let paths: Vec<&str> = dir_scan.files.iter().map(|f| f.rel.as_str()).collect();
    assert!(paths.binary_search(&"sub/f0.txt").is_err());
    assert!(paths.binary_search(&"sub/new.txt").is_ok());

    let full = scan();
    assert_eq!(full.files.len(), 520);
    let leftover: i64 = conn
        .query_row("SELECT COUNT(*) FROM cache_patch", [], |r| r.get(0))
        .unwrap();
    assert_eq!(leftover, 0, "a full scan clears the overlay");
    let rebuilt = scan();
    assert_eq!(rebuilt.cached, 520, "the rebuilt base answers again");

    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_dirty_directory_rescans_only_that_subtree() {
    let (conn, root) = gc_disk_repo("dirty-dir");
    std::fs::write(root.join("keep.txt"), "keep\n").unwrap();
    std::fs::create_dir_all(root.join("old")).unwrap();
    std::fs::write(root.join("old/gone.txt"), "gone\n").unwrap();
    let rules = crate::store::walk::IgnoreRules::new(Vec::new());
    let attrs = crate::support::attributes::Rules::load(&root);
    let first =
        crate::store::cache::scan_with_cache_opts(&conn, &root, &rules, &attrs, false).unwrap();
    assert_eq!(first.files.len(), 2);

    // A directory created with files in the same burst: the journal only names the directory.
    std::fs::create_dir_all(root.join("new/sub")).unwrap();
    std::fs::write(root.join("new/a.txt"), "alpha\n").unwrap();
    std::fs::write(root.join("new/sub/b.txt"), "beta\n").unwrap();
    // An existing directory gains a file and loses one, still reported as one directory event.
    std::fs::write(root.join("old/next.txt"), "next\n").unwrap();
    std::fs::remove_file(root.join("old/gone.txt")).unwrap();

    let dirty = ["new".to_string(), "old".to_string()];
    let scan = crate::store::cache::scan_with_dirty(&conn, &root, &rules, &attrs, &dirty)
        .unwrap()
        .expect("a directory event must not fall back to the full walk");
    let paths: Vec<&str> = scan.files.iter().map(|f| f.rel.as_str()).collect();
    assert_eq!(
        paths,
        vec!["keep.txt", "new/a.txt", "new/sub/b.txt", "old/next.txt"]
    );
    assert_eq!(
        scan.rehashed, 3,
        "only files inside the two subtrees changed"
    );
    assert_eq!(
        scan.cached, 1,
        "keep.txt stays a cache hit and is never rehashed"
    );
    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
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
fn merge_bases_walks_each_side_once_whatever_the_shared_history_length() {
    // The defect this guards: `merge_bases` walked the whole ancestry of every common ancestor
    // to decide which ones were best. Two branches that forked at the tip share the whole lineage
    // below the fork, so that was n walks over n rows: n^2 for a fork at the top of a long line.
    // The statement count could not see it - the parent map was read once either way - so this
    // counts the walks.
    fn walks_for(n: usize) -> usize {
        let conn = mem_db();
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
        super::graph::walk_calls_during_for_test(|| {
            let _ = merge_bases(&conn, "left", "right").unwrap();
        })
    }

    let small = walks_for(8);
    let large = walks_for(400);
    assert_eq!(
        small, large,
        "walking common ancestors must not repeat per ancestor: {small} walks over a short \
         history, {large} over one fifty times longer"
    );
    assert!(
        large <= 2,
        "a merge base over 400 shared ancestors took {large} walks; one per side is enough"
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
fn reading_the_bfs_and_first_parent_chain_does_not_grow_with_the_history() {
    // `ancestors_bfs` and `first_parent_chain` used to ask the database for one row per visited
    // changeset, so a linear history of n cost n statements. Same property as the merge-base test
    // above: one read of the parent table answers all of it, whatever the length.
    fn count_for(n: usize, f: impl Fn(&Connection)) -> usize {
        let mut conn = mem_db();
        for i in 0..n {
            let id = format!("c{i}");
            let parent = if i == 0 {
                None
            } else {
                Some(format!("c{}", i - 1))
            };
            add_cs(&conn, &id, parent.as_deref(), None);
        }
        statements_during(&mut conn, |c| f(c))
    }

    let bfs_small = count_for(8, |c| {
        let _ = ancestors_bfs(c, "c7").unwrap();
    });
    let bfs_large = count_for(400, |c| {
        let _ = ancestors_bfs(c, "c399").unwrap();
    });
    assert_eq!(
        bfs_small, bfs_large,
        "ancestors_bfs read the table per changeset: {bfs_small} statements over 8 changesets, \
         {bfs_large} over 400"
    );
    assert!(
        bfs_large <= 2,
        "a 400-changeset BFS took {bfs_large} statements; the parent table should be read once"
    );

    let chain_small = count_for(8, |c| {
        let _ = first_parent_chain(c, "c7").unwrap();
    });
    let chain_large = count_for(400, |c| {
        let _ = first_parent_chain(c, "c399").unwrap();
    });
    assert_eq!(
        chain_small, chain_large,
        "first_parent_chain read the table per changeset: {chain_small} statements over 8 \
         changesets, {chain_large} over 400"
    );
    assert!(
        chain_large <= 2,
        "a 400-changeset first-parent chain took {chain_large} statements; the parent table \
         should be read once"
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

/// `is_ancestor` must not materialise the whole changeset table to answer one boolean.
///
/// It used to call `graph_index`, which selects every row of `changesets` into a `HashMap` and then
/// walks that map to the end before asking whether the target was among the results. `landed` asks
/// this question before its own walk, so a deep history paid the full read twice.
///
/// The quantity asserted is rows materialised, not statements and not a duration. `graph_index`
/// reads the whole table in ONE statement, so a statement counter cannot see this; and a count does
/// not move when the machine is busy, unlike a timer.
#[test]
fn is_ancestor_reads_the_rows_it_walks_not_the_whole_table() {
    let conn = mem_db();
    let mut ids = Vec::new();
    for i in 1..=400 {
        let id = format!("cs{i}");
        let parent = if i == 1 {
            None
        } else {
            Some(format!("cs{}", i - 1))
        };
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch,generation)
             VALUES(?1,'m','a',?2,'committed',?3,'main',?2)",
            params![id, i as i64, parent],
        )
        .unwrap();
        ids.push(id);
    }
    let near = ids[ids.len() - 11].clone();
    let tip = ids[ids.len() - 1].clone();

    let rows = crate::store::graph::rows_read_during_for_test(|| {
        assert!(
            is_ancestor(&conn, &near, &tip).unwrap(),
            "near is an ancestor"
        );
    });
    assert_eq!(
        rows, 0,
        "is_ancestor materialised {rows} of 400 changeset rows; the walk reads the rows it visits, \
         so the whole-map read must not happen at all"
    );

    // A "no" answer still has to be right, and it is the case the generation floor carries without
    // a walk at all.
    assert!(
        !is_ancestor(&conn, &tip, &near).unwrap(),
        "a descendant is not the ancestor of its own ancestor"
    );
    // A root asked about a tip must still answer yes after walking the whole chain, which is the
    // case where the row count is supposed to be large.
    assert!(is_ancestor(&conn, &ids[0], &tip).unwrap(), "root -> tip");

    // The counter is not a stub: a caller that does ask for the map still pays for every row, which
    // is the cost this change keeps away from `is_ancestor`.
    let whole = crate::store::graph::rows_read_during_for_test(|| {
        let _ = crate::store::graph_index(&conn).unwrap();
    });
    assert_eq!(whole, 400, "graph_index still materialises every row");
}

/// The generation floor has to be a measurement, not a claim: the same question answered by the
/// plain walk and by the pruned walk must expand different numbers of nodes, and the pruned answer
/// must be the same. A shortcut that expands the same set is a shortcut that does nothing.
#[test]
fn generation_floor_prunes_the_ancestry_walk() {
    let conn = mem_db();
    // A linear history of 60 changesets with generations recorded, which is what `commit_one`
    // writes on a real store. The root is cs1 and each child is one more than its parent.
    for i in 1..=60 {
        let id = format!("cs{i}");
        let parent = if i == 1 {
            None
        } else {
            Some(format!("cs{}", i - 1))
        };
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch,generation)
             VALUES(?1,'m','a',?2,'committed',?3,'main',?4)",
            params![id, i as i64, parent, i as i64],
        )
        .unwrap();
    }

    let index = graph_index(&conn).unwrap();
    // Old behaviour: walk everything from the tip.
    let plain = crate::store::graph::nodes_expanded_during_for_test(|| {
        let _ = walk_ancestors(&index.parents, "cs60");
    });
    // New behaviour: ask about cs30, so the floor is generation 30 and the 30 older nodes are
    // never expanded. The node at the floor itself is still visited, which is why the count is 31.
    let pruned = crate::store::graph::nodes_expanded_during_for_test(|| {
        let _ = walk_ancestors_above(&index, "cs60", Some(30));
    });
    assert_eq!(plain, 60, "the plain walk expands every node");
    assert!(
        pruned < plain,
        "the floor must cut the walk: plain {plain}, pruned {pruned}"
    );
    assert_eq!(
        pruned, 31,
        "cs60 down to cs30 inclusive: everything below the floor is skipped"
    );

    // With the floor at the candidate's own generation the walk still answers correctly, which is
    // the property that matters: pruning must never turn a "yes" into a "no".
    assert!(is_ancestor(&conn, "cs1", "cs60").unwrap(), "root -> tip");
    assert!(is_ancestor(&conn, "cs30", "cs60").unwrap(), "middle -> tip");
    assert!(!is_ancestor(&conn, "cs60", "cs1").unwrap(), "tip -> root");
    assert!(
        !is_ancestor(&conn, "cs2", "cs1").unwrap(),
        "child -> parent"
    );
}

/// A store that predates the generation column must still answer every ancestry question. The
/// pruning is an optimisation on data that exists, never a requirement.
#[test]
fn a_store_without_generations_still_walks_the_whole_history() {
    let conn = mem_db();
    add_cs(&conn, "cs1", None, None);
    add_cs(&conn, "cs2", Some("cs1"), None);
    add_cs(&conn, "cs3", Some("cs2"), None);
    // add_cs leaves generation NULL, which is exactly the pre-backfill shape.
    let gen: Option<i64> = conn
        .query_row(
            "SELECT generation FROM changesets WHERE id = 'cs1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        gen, None,
        "this test is only meaningful on NULL generations"
    );
    assert!(is_ancestor(&conn, "cs1", "cs3").unwrap());
    assert!(!is_ancestor(&conn, "cs3", "cs1").unwrap());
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
fn merge_bases_of_a_changeset_with_itself_is_itself_without_any_walk() {
    // `merge-base HEAD HEAD` is how a tool asks the question, and the fast-forward shortcut below
    // only covers two different ids. Without this guard it built the parent map and walked both
    // sides to conclude the obvious.
    let conn = mem_db();
    add_cs(&conn, "cs1", None, None);
    add_cs(&conn, "cs2", Some("cs1"), None);
    add_cs(&conn, "cs3", Some("cs2"), None);
    let walks = super::graph::walk_calls_during_for_test(|| {
        assert_eq!(
            merge_bases(&conn, "cs3", "cs3").unwrap(),
            vec!["cs3".to_string()]
        );
    });
    assert_eq!(
        walks, 0,
        "a changeset against itself needs no ancestry walk"
    );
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
            )) as Box<dyn std::error::Error + Send + Sync>)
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
        "UPDATE objects SET content = X'00' WHERE hash = ?1",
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
    let hash = put_legacy_sidecar(&conn, &d, &body);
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
        // A commit writes the immutable tree now, so the refusal has to sit on `tree_entries`.
        // Guarding `branch_tree_bin` was left behind by the change and made this test pass for a
        // reason that no longer existed.
        "CREATE TRIGGER refuse_tree BEFORE INSERT ON tree_delta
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
                Ok(text) => Err(format!(
                    "a two-link cycle has no base, yet the read returned: {text:?}"
                )),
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
fn gc_removes_the_chunk_files_of_an_object_it_collected() {
    // The rows and the files are two stores. Deleting `file_chunks` after the file sweep left every
    // chunk looking referenced, so gc reported success and the bytes stayed. A branch delete that
    // prunes a large body hit exactly this.
    let (conn, root) = gc_disk_repo("chunk-gc-files");
    let body: Vec<u8> = (0..(400 * 1024)).map(|i| (i * 31 + 7) as u8).collect();
    let hash = put_object_bytes(&conn, &body).unwrap();
    assert!(object_is_chunked(&conn, &hash));
    let files_before = count_files(&crate::store::chunks::dir(&root));
    assert!(files_before > 0, "the fixture must have chunk files");

    let removed = gc(&conn).unwrap();
    assert!(removed >= 1, "the unreferenced object must be collected");
    assert_eq!(
        count_files(&crate::store::chunks::dir(&root)),
        0,
        "chunk files outlived the object and their rows"
    );
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);

    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
}

fn count_files(dir: &std::path::Path) -> usize {
    let mut n = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            n += count_files(&p);
        } else {
            n += 1;
        }
    }
    n
}

#[test]
fn a_new_file_with_a_shared_prologue_is_stored_against_a_neighbour() {
    // P4: a path the store has never seen can share a prologue with an existing object. Before this,
    // the only base was the previous version of the same path, so a tree of generated files stored
    // every copy of the prologue again. `find_delta_base` has to choose a whole object, not a
    // delta, so the new chain stays one level deep.
    let conn = mem_db();
    let prologue: String = (0..200)
        .map(|n| format!("shared prologue line {n:04} with enough text to matter\n"))
        .collect();
    let first = format!("{prologue}tail first\n");
    let second = format!("{prologue}tail second\n");
    let distinct = format!("{}another first line\n", "x".repeat(prologue.len()));

    let h_first = put_object(&conn, &first).unwrap();
    let h_second = put_object_against(&conn, &second, None).unwrap();

    let base: Option<i64> = conn
        .query_row(
            "SELECT base_id FROM objects WHERE hash = ?1",
            params![&h_second],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .flatten();
    let first_id: i64 = conn
        .query_row(
            "SELECT id FROM objects WHERE hash = ?1",
            params![&h_first],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        base,
        Some(first_id),
        "the shared prologue must be stored as one delta against the whole first object"
    );
    assert_eq!(
        get_object(&conn, &h_second).unwrap(),
        second,
        "the delta must rebuild the second body byte for byte"
    );

    // A body that shares no prefix with the candidate must stay whole: a pointer costs more than the
    // seven-byte body it would replace, which is the failure `docs/decisions.md` records.
    let h_distinct = put_object_against(&conn, &distinct, None).unwrap();
    let distinct_base: Option<i64> = conn
        .query_row(
            "SELECT base_id FROM objects WHERE hash = ?1",
            params![&h_distinct],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
        .flatten();
    assert_eq!(
        distinct_base, None,
        "an unrelated body must not pay for a base"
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
    let hash = put_legacy_sidecar(&conn, &d, &body);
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

#[test]
fn an_old_store_gains_object_ids_without_losing_a_name() {
    // The migration runs once on a store written before the `_bin` tables existed. It has to convert
    // three tables, keep every hex name readable through the view, and keep a hash that has no object
    // row (a damaged store, or a synthetic hash) rather than turning it into NULL.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE objects (
            hash TEXT PRIMARY KEY, content BLOB NOT NULL, size INTEGER NOT NULL,
            compressed INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL,
            group_id INTEGER, offset INTEGER, length INTEGER, sidecar INTEGER NOT NULL DEFAULT 0,
            base_hash TEXT);
        CREATE TABLE file_versions (
            path TEXT NOT NULL, version INTEGER NOT NULL, hash TEXT NOT NULL,
            changeset_id TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (path, version));
        CREATE TABLE changeset_files (
            changeset_id TEXT NOT NULL, path TEXT NOT NULL, old_hash TEXT, new_hash TEXT, mode TEXT,
            PRIMARY KEY (changeset_id, path));
        CREATE TABLE branch_tree (
            branch TEXT NOT NULL, path TEXT NOT NULL, hash TEXT NOT NULL, PRIMARY KEY (branch, path));
        "#,
    )
    .unwrap();
    let good = "a".repeat(64);
    let dangling = "b".repeat(64);
    conn.execute(
        "INSERT INTO objects(hash, content, size, created_at) VALUES (?1, x'00', 1, 0)",
        rusqlite::params![good],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
         VALUES ('kept.txt', 1, ?1, 'cs1', 0)",
        rusqlite::params![good],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files VALUES ('cs1', 'gone.txt', NULL, ?1, NULL)",
        rusqlite::params![dangling],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO branch_tree VALUES ('main', 'kept.txt', ?1)",
        rusqlite::params![good],
    )
    .unwrap();

    assert!(super::object_ids::upgrade(&conn).unwrap());
    assert_eq!(
        conn.query_row(
            "SELECT hash FROM file_versions WHERE path = 'kept.txt'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        good
    );
    assert_eq!(
        conn.query_row(
            "SELECT new_hash FROM changeset_files WHERE path = 'gone.txt'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        dangling,
        "a name with no object row must survive as a name, not become NULL"
    );
    conn.execute(
        "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
         VALUES ('new.txt', 1, ?1, 'cs1', 0)",
        rusqlite::params![good],
    )
    .unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM file_versions", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert!(
        !super::object_ids::upgrade(&conn).unwrap(),
        "a second open must not convert again"
    );
}

#[test]
fn changeset_files_deduplicates_without_a_unique_autoindex() {
    // The view's INSERT trigger deletes the previous row for the pair. Without that, removing the
    // UNIQUE constraint would let a later write duplicate a path within one changeset.
    let conn = mem_db();
    let hash = "a".repeat(64);
    let insert =
        "INSERT INTO changeset_files(changeset_id, path, new_hash) VALUES ('cs1', 'a.txt', ?1)";
    conn.execute(insert, rusqlite::params![hash]).unwrap();
    conn.execute(insert, rusqlite::params![hash]).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM changeset_files WHERE changeset_id = 'cs1' AND path = 'a.txt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "a repeated write must replace, not duplicate");
    let autoindex: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
             AND tbl_name = 'changeset_files_bin' AND sql IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(autoindex, 0, "the pair must not pay for a UNIQUE autoindex");
}

#[test]
fn objects_are_found_through_a_short_hash_prefix() {
    let conn = mem_db();
    let hash = put_object(&conn, "prefix lookup\n").unwrap();
    let found: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM objects
             WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            rusqlite::params![hash],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(found, 1, "the prefix index must find the full name");
    let index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_objects_hash_prefix'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(index, 1, "the 16-byte prefix index is part of the schema");
}

/// Reading one changeset's file list must use that changeset, not the whole path index.
///
/// `detect_renames_raw` and `detect_copies_raw` - the rename and copy detection behind `show`,
/// `log --follow` and the MCP history tool - both ask `SELECT path, old_hash, new_hash FROM
/// changeset_files WHERE changeset_id = ?1 ORDER BY path`. Without an index leading with
/// `changeset_id`, `EXPLAIN QUERY PLAN` answered `SCAN cf USING INDEX idx_cf_path`: every call read
/// one entry per file in the repository, so detecting renames in a 1000-file project cost the same
/// as scanning 1000 files per commit. The composite index also supplies the `ORDER BY path`, which
/// stops the six-way object join from feeding a temp B-tree sort.
#[test]
fn one_changeset_file_list_reads_through_its_own_index() {
    let conn = mem_db();
    let query = "SELECT path, old_hash, new_hash FROM changeset_files
                 WHERE changeset_id = ?1 ORDER BY path";
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
        .unwrap()
        .query_map(["cs1"], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let joined = plan.join(" | ");
    assert!(
        joined.contains("idx_cf_changeset"),
        "a per-changeset read must reach idx_cf_changeset; plan was: {joined}"
    );
    assert!(
        !joined.contains("idx_cf_path") && !joined.contains("TEMP B-TREE"),
        "a per-changeset read must not scan by path or sort; plan was: {joined}"
    );
    let index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_cf_changeset'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(index, 1, "the index has to be in the schema for new stores");
}

/// A store written before `idx_cf_changeset` gains it on the next open.
///
/// `init_schema` is skipped for a store already at the current version, so an index added only
/// there would never reach repositories that existed first. The migration path is the only one an
/// upgrade takes, and the stamp is what closes it.
#[test]
fn a_store_from_before_the_changeset_index_gains_it() {
    let d = std::env::temp_dir().join(format!(
        "gesta-changeset-index-migrate-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = open_db(&d).unwrap();
    init_schema(&conn).unwrap();
    conn.execute_batch(
        "DROP INDEX idx_cf_changeset;
         INSERT INTO changeset_files_bin(changeset_id, path, old_id, new_id, mode)
             VALUES('cs1', 'a.txt', NULL, 1, NULL);",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 16i64).unwrap();
    // The connection's schema cache would otherwise answer from memory; `migrate` invalidates it
    // through `init_schema`, but the test's own check uses `sqlite_master` directly.
    assert!(
        migrate(&conn).unwrap(),
        "a schema 16 store must take the migration"
    );
    let index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_cf_changeset'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(index, 1, "the index must arrive with the migration");
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM changeset_files WHERE changeset_id = 'cs1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "the existing row must survive the migration");
    let _ = std::fs::remove_dir_all(&d);
}

/// A store created before tags could be signed opens with the new columns and keeps its rows.
///
/// SQLite has no `ADD COLUMN IF NOT EXISTS`, so the only way an old repository gains a column is the
/// probe in `migrate`. Without it, `tag --sign` fails with "no such column: signature" on every
/// repository that predates the feature - the migration is the feature for existing users.
#[test]
fn a_store_from_before_signed_tags_gains_its_columns() {
    let d = std::env::temp_dir().join(format!("gesta-tag-migrate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    // `open_db` wants the repository directory, not just its parent: the database lives in
    // `.gesta/`, exactly as `gesta init` leaves it.
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = open_db(&d).unwrap();
    init_schema(&conn).unwrap();
    // The shape a v5 store has: the table, without the two columns signing added.
    conn.execute_batch(
        "ALTER TABLE tags DROP COLUMN signature;
         ALTER TABLE tags DROP COLUMN signer;",
    )
    .unwrap();
    super::schema::invalidate_columns("tags");
    conn.execute(
        "INSERT INTO tags(name, changeset_id, message, created_at) VALUES('v0','cs0',NULL,1)",
        [],
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 5i64).unwrap();

    assert!(
        migrate(&conn).unwrap(),
        "a v5 store must take the migration"
    );
    let cols = table_columns(&conn, "tags").unwrap();
    assert!(
        cols.iter().any(|c| c == "signature"),
        "signature missing: {cols:?}"
    );
    assert!(
        cols.iter().any(|c| c == "signer"),
        "signer missing: {cols:?}"
    );

    // The row that was already there survives, and it is unsigned: a migration that filled in a
    // signature would be inventing a claim no key made.
    let (target, signature): (String, Option<String>) = conn
        .query_row(
            "SELECT changeset_id, signature FROM tags WHERE name = 'v0'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(target, "cs0");
    assert!(signature.is_none(), "the old row must stay unsigned");
    let stamped: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(
        stamped, SCHEMA_VERSION,
        "the store must be stamped at its new shape"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// Asking a tree about a few paths answers the same as building it and looking.
///
/// `tree_at` costs the whole tree - 244 ms on the 97,399-path Linux import - and `status` used it to
/// answer a question about the three paths that were missing. `paths_in_tree` asks the same tree for
/// those paths by primary key. This pins the equivalence, because a faster answer that disagrees with
/// the slow one is not a speed-up: an earlier version of the helper walked `tree_delta` instead of
/// `changeset_files` and disagreed on a tree written before the overlay existed.
///
/// The fixture is built with store primitives only. `src/store` may not call into `src/repo`; the
/// layering test enforces it, and the first version of this called `repo::create_changeset`.
#[test]
fn asking_a_tree_about_a_few_paths_matches_building_it() {
    use rusqlite::params;
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();

    let kept = crate::store::put_object(&conn, "kept\n").unwrap();
    let gone = crate::store::put_object(&conn, "gone\n").unwrap();
    conn.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, generation)
         VALUES('cs1', 'm', 't', 1, 'committed', NULL, 1)",
        [],
    )
    .unwrap();
    for (path, hash) in [("kept.txt", &kept), ("gone.txt", &gone)] {
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, new_hash) VALUES('cs1', ?1, ?2)",
            params![path, hash],
        )
        .unwrap();
    }

    let whole = crate::store::tree_at(&conn, "cs1").unwrap();
    assert_eq!(whole.len(), 2, "the fixture must hold both paths");

    let asked: Vec<String> = ["kept.txt", "gone.txt", "never-there.txt"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let found = crate::store::paths_in_tree(&conn, "cs1", &asked).unwrap();
    let expected: std::collections::HashSet<String> =
        whole.iter().map(|(p, _)| p.clone()).collect();

    assert_eq!(
        found, expected,
        "paths_in_tree and tree_at must agree on the same tree"
    );
    assert!(
        !found.contains("never-there.txt"),
        "a path the tree never named must not be answered"
    );

    // An unknown changeset answers nothing rather than failing: that is what `tree_at` does, and the
    // caller reads an empty set as "was never checked out".
    let none = crate::store::paths_in_tree(&conn, "cs-does-not-exist", &asked).unwrap();
    assert!(none.is_empty(), "{none:?}");
}

/// A path deleted by the newest changeset that names it is not in the tree, even though an older
/// changeset put it there. `tree_at` resolves this by taking the first row seen in distance order, and
/// `paths_in_tree` has to make the same choice or `status` will call a deleted file one that never
/// arrived.
#[test]
fn a_path_deleted_by_the_newest_changeset_is_not_in_the_tree() {
    use rusqlite::params;
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();

    let blob = crate::store::put_object(&conn, "content\n").unwrap();
    conn.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, generation)
         VALUES('cs1', 'add', 't', 1, 'committed', NULL, 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id, path, new_hash) VALUES('cs1', 'x.txt', ?1)",
        params![blob],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, generation)
         VALUES('cs2', 'remove', 't', 2, 'committed', 'cs1', 2)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id, path, old_hash) VALUES('cs2', 'x.txt', ?1)",
        params![blob],
    )
    .unwrap();

    let asked = vec!["x.txt".to_string()];
    let at_one = crate::store::paths_in_tree(&conn, "cs1", &asked).unwrap();
    assert!(at_one.contains("x.txt"), "cs1 added it: {at_one:?}");

    let at_two = crate::store::paths_in_tree(&conn, "cs2", &asked).unwrap();
    let whole_two: std::collections::HashSet<String> = crate::store::tree_at(&conn, "cs2")
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert!(
        !at_two.contains("x.txt"),
        "cs2 deleted it, and tree_at agrees: {whole_two:?}"
    );
    assert!(
        !whole_two.contains("x.txt"),
        "tree_at must agree: {whole_two:?}"
    );
}

/// Above `BOUND_LIMIT` the helper stops binding the paths and goes through a temporary table, and that
/// branch had no test: four mutants of the two comparisons it rests on survived a `cargo-mutants` run
/// (`paths.len() > BOUND_LIMIT` to `==`, `<`, `>=`, and `d < entry.0` to `<=`) because every fixture in
/// this file asks about two or three paths.
///
/// The branch is not decoration. It exists because a caller can pass every path in the repository - a
/// deleted working tree makes all 100,000 of them missing - and binding that many fails:
///
///     rc 1, "?,?,?,... AND cf.changeset_id IN (?) at offset 65656"
///
/// **What this test can and cannot pin.** It pins that the table branch answers correctly at a size
/// past the threshold (700 paths), which is what the `>=` and `>` mutants break. It cannot pin the
/// threshold's exact value or the `<=` in the ranking: at 700 paths both branches return the same
/// answer, because the temporary table and the bound list differ only where SQLite's parameter limit
/// bites, and reaching that here would mean 33,000 rows in a unit test. Those four mutants are
/// equivalent within the range a unit test can build, and this comment is the record of it rather
/// than a claim that they are caught.
#[test]
fn more_paths_than_the_bound_limit_still_gets_the_right_answer() {
    use rusqlite::params;
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();

    let blob = crate::store::put_object(&conn, "body\n").unwrap();
    conn.execute(
        "INSERT INTO changesets(id, message, author, created_at, status, parent, generation)
         VALUES('cs1', 'm', 't', 1, 'committed', NULL, 1)",
        [],
    )
    .unwrap();

    // 700 present paths, which is past BOUND_LIMIT (500), plus three that are not in the tree.
    const PRESENT: usize = 700;
    {
        let mut stmt = conn
            .prepare(
                "INSERT INTO changeset_files(changeset_id, path, new_hash) VALUES('cs1', ?1, ?2)",
            )
            .unwrap();
        for i in 0..PRESENT {
            stmt.execute(params![format!("f{i}.txt"), &blob]).unwrap();
        }
    }

    let mut asked: Vec<String> = (0..PRESENT).map(|i| format!("f{i}.txt")).collect();
    asked.push("absent-1.txt".into());
    asked.push("absent-2.txt".into());
    asked.push("absent-3.txt".into());

    let found = crate::store::paths_in_tree(&conn, "cs1", &asked).unwrap();
    assert_eq!(
        found.len(),
        PRESENT,
        "every path the tree names must be answered, and no path it does not"
    );
    assert!(found.contains("f0.txt"));
    assert!(found.contains(&format!("f{}.txt", PRESENT - 1)));
    for absent in ["absent-1.txt", "absent-2.txt", "absent-3.txt"] {
        assert!(!found.contains(absent), "{absent} must not be answered");
    }

    // And it must still agree with the tree it claims to describe, which is the whole point.
    let whole: std::collections::HashSet<String> = crate::store::tree_at(&conn, "cs1")
        .unwrap()
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(found, whole);
}

/// `tree_at` walks the reachable changesets newest first and takes the first row it sees for a path.
/// That ranking is what makes a deletion win over an older add, and nothing else does: the SQL returns
/// rows in whatever order SQLite likes.
///
/// A `cargo-mutants` run replaced the guard `*best <= d` with `false`, which makes every row overwrite
/// the one before it, and **257 store tests passed**. The two tests that look like they cover this do
/// not: they happen to receive the rows in an order where last-written is also correct, so they assert
/// the right answer for the wrong reason. Measured on this test with the mutant applied: it fails.
///
/// Three levels, because two is not enough to distinguish "ranked" from "last row wins": the rows are
/// inserted oldest first, so a reader that overwrites blindly ends up with the oldest hash.
#[test]
fn a_merge_tree_keeps_the_first_parent_version_of_a_path() {
    use rusqlite::params;
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();
    let a = crate::store::put_object(&conn, "A\n").unwrap();
    let b = crate::store::put_object(&conn, "B\n").unwrap();
    let c = crate::store::put_object(&conn, "C\n").unwrap();

    // main: x=A, y=B. topic branches from it and changes y=C. The merge keeps main's tree,
    // so y must stay B even though the topic row for y is nearer than the row that added it.
    add_cs(&conn, "cs1", None, None);
    add_cs(&conn, "cs2", Some("cs1"), None); // main
    add_cs(&conn, "cs3", Some("cs1"), None); // topic
    add_cs(&conn, "cs4", Some("cs2"), Some("cs3")); // merge
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,new_hash) VALUES('cs1','x',?1),('cs1','y',?2)",
        params![a, b],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash) VALUES('cs3','y',?1,?2)",
        params![b, c],
    )
    .unwrap();

    let tree = crate::store::tree_at(&conn, "cs4").unwrap();
    let y = tree
        .iter()
        .find(|(path, _)| path == "y")
        .map(|(_, hash)| hash.as_str());
    assert_eq!(y, Some(b.as_str()), "the merge kept main's y: {tree:?}");
}

#[test]
fn the_nearest_changeset_wins_over_a_later_row_in_query_order() {
    use rusqlite::params;
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();

    let a = crate::store::put_object(&conn, "A\n").unwrap();
    let b = crate::store::put_object(&conn, "B\n").unwrap();

    // cs1 adds x=A, cs2 changes it to B, cs3 deletes it. Inserted in that order, so the row order the
    // query returns has the newest last - the opposite of what the ranking must produce.
    let chain: [(&str, Option<&str>, i64); 3] = [
        ("cs1", None, 1),
        ("cs2", Some("cs1"), 2),
        ("cs3", Some("cs2"), 3),
    ];
    for (id, parent, gen) in chain {
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,generation) \
             VALUES(?1,'m','t',?2,'committed',?3,?4)",
            params![id, gen, parent, gen],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,new_hash) VALUES('cs1','x',?1)",
        params![a],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash) VALUES('cs2','x',?1,?2)",
        params![a, b],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,old_hash) VALUES('cs3','x',?1)",
        params![b],
    )
    .unwrap();

    let at_one = crate::store::tree_at(&conn, "cs1").unwrap();
    assert_eq!(at_one.len(), 1, "cs1 must hold x: {at_one:?}");
    assert_eq!(at_one[0].1, a, "cs1 must answer the hash it added");

    let at_two = crate::store::tree_at(&conn, "cs2").unwrap();
    assert_eq!(at_two.len(), 1, "cs2 must hold x: {at_two:?}");
    assert_eq!(
        at_two[0].1, b,
        "cs2 changed x to B, so B must win over the older A"
    );

    let at_three = crate::store::tree_at(&conn, "cs3").unwrap();
    assert!(
        at_three.is_empty(),
        "cs3 deleted x, so the tree must not hold it: {at_three:?}"
    );
}

/// Row order from the `changeset_files` query is not guaranteed: the statement has no `ORDER BY`, and
/// the ranking in `tree_at_with_mode` is what decides which row wins. A reader that lets the last row
/// overwrite the first is correct only while SQLite happens to return the newest row first.
///
/// That is what a `cargo-mutants` run found: replacing the guard `*best <= d` with `false` - so every
/// row overwrites - left all 257 store tests passing. They pass because every existing fixture inserts
/// the oldest file row first. This test inserts the **newest row first**, which is a legal order for a
/// statement with no `ORDER BY`, and the mutant then answers the stale hash.
///
/// Measured: with the mutant applied this test fails and prints cs1's hash for a tree where cs2 changed
/// the file. With the real guard it answers cs2's hash.
#[test]
fn the_newest_row_wins_even_when_the_query_returns_it_first() {
    use rusqlite::params;
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();

    let a = crate::store::put_object(&conn, "A\n").unwrap();
    let b = crate::store::put_object(&conn, "B\n").unwrap();

    for (id, parent, gen) in [("cs1", None as Option<&str>, 1i64), ("cs2", Some("cs1"), 2)] {
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,generation) \
             VALUES(?1,'m','t',?2,'committed',?3,?4)",
            params![id, gen, parent, gen],
        )
        .unwrap();
    }

    // The row for the newer changeset goes in FIRST, so a last-row-wins reader keeps the older hash.
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash) VALUES('cs2','x',?1,?2)",
        params![a, b],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,new_hash) VALUES('cs1','x',?1)",
        params![a],
    )
    .unwrap();

    let tree = crate::store::tree_at(&conn, "cs2").unwrap();
    assert_eq!(tree.len(), 1, "cs2 must hold x: {tree:?}");
    assert_eq!(
        tree[0].1, b,
        "cs2 changed x to B; the older row from cs1 must not win regardless of row order"
    );
}

/// A store written by a newer binary is refused, and a store at the current version is not re-migrated.
///
/// `migrate` compared the two numbers in one direction only: `user_version >= SCHEMA_VERSION` returned
/// early and said false. A store from a future version therefore took the same branch as a store that
/// was already current - no error, no migration, no message - and the older binary then read tables and
/// columns it had never written as if they were its own shape. Downgrading is the case that reaches
/// this, and it is the one case where doing nothing is worse than refusing.
///
/// The other half matters as much: a store at exactly `SCHEMA_VERSION` must still skip the body, because
/// running 28 idempotent CREATE statements on every open is what made the cost of opening grow with the
/// database.
#[test]
fn a_store_from_a_newer_binary_is_refused_and_a_current_one_is_not_re_migrated() {
    let conn = mem_db();
    init_schema(&conn).unwrap();

    // At the current version: no migration, no error.
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .unwrap();
    assert!(
        !migrate(&conn).unwrap(),
        "a current store must not re-migrate"
    );

    // One past the current version: refused, and the message names both numbers so a reader can act.
    conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    let e = migrate(&conn).expect_err("a newer store must be refused");
    let msg = e.to_string();
    assert!(msg.contains(&(SCHEMA_VERSION + 1).to_string()), "{msg}");
    assert!(msg.contains(&SCHEMA_VERSION.to_string()), "{msg}");
    assert!(msg.contains("newer"), "{msg}");

    // And an older store still migrates rather than being refused with it.
    conn.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
        .unwrap();
    assert!(migrate(&conn).unwrap(), "an older store must still migrate");
}

/// A table added to the migration body must come with a `SCHEMA_VERSION` bump, or no repository that
/// has already stamped the old number ever runs the body again and the table never exists.
///
/// This is how `checkpoints` shipped broken once: 0.13.3 stamped 8, 0.14.0 added the table under the
/// same 8, and `gesta checkpoint save` against a 0.13.3 repository answered `no such table:
/// checkpoints`. The fixture is that repository - a full 0.13.3 shape, the table dropped, and the
/// version 0.13.3 itself wrote.
#[test]
fn a_repository_stamped_by_0_13_3_gains_the_checkpoints_table() {
    let conn = mem_db();
    init_schema(&conn).unwrap();
    // The first migrate writes the tables `init_schema` does not carry, across the whole shape.
    migrate(&conn).unwrap();
    conn.execute_batch("DROP TABLE IF EXISTS checkpoints")
        .unwrap();
    conn.pragma_update(None, "user_version", 8i64).unwrap();

    assert!(
        migrate(&conn).unwrap(),
        "a repository one version behind must migrate"
    );
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='checkpoints'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        tables, 1,
        "a table added in this release must reach a repository that stamped the previous one"
    );
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION
    );
}

#[test]
#[cfg(unix)]
fn opening_a_store_stops_other_accounts_reading_it() {
    // A repository made under the usual umask is 0644 inside a 0755 directory, and that database
    // holds every blob committed to the repository. The group bit is a deliberate setup for a shared
    // repository, so the fix removes only the "other" bit; this test pins both halves.
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!("gesta-store-mode-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();

    let db = db_path(&root);
    std::fs::write(&db, b"").unwrap();
    for p in [&db, &root.join(".gesta")] {
        std::fs::set_permissions(
            p,
            std::fs::Permissions::from_mode(if p == &db { 0o644 } else { 0o755 }),
        )
        .unwrap();
    }
    for suffix in ["-wal", "-shm"] {
        let mut s = db.as_os_str().to_os_string();
        s.push(suffix);
        let p = std::path::PathBuf::from(s);
        std::fs::write(&p, b"").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert_eq!(
        std::fs::metadata(&db).unwrap().permissions().mode() & 0o777,
        0o644,
        "the fixture must start world readable"
    );

    let conn = open_db(&root).unwrap();

    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode(&db),
        0o640,
        "the store must stop being readable by other accounts"
    );
    assert_eq!(mode(&root.join(".gesta")), 0o750, "the directory must too");
    for suffix in ["-wal", "-shm"] {
        let mut s = db.as_os_str().to_os_string();
        s.push(suffix);
        assert_eq!(
            mode(std::path::Path::new(&s)),
            0o640,
            "a log beside the store carries the same rows, so it is tightened too"
        );
    }

    // A group-shared layout is left as the owner set it: this drops a stray "other" bit, it does not
    // impose 0600 on a repository somebody deliberately shared with a group.
    drop(conn);
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o640)).unwrap();
    let _ = open_db(&root).unwrap();
    assert_eq!(mode(&db), 0o640);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_encrypted_store_needs_its_passphrase_and_survives_the_round_trip() {
    // SQLCipher has to be transparent to every row and opaque to anyone reading the file. The check
    // covers both: a file plaintext search must not find the payload or the SQLite header, a missing
    // or wrong passphrase must be refused with the environment variable named, and encrypt ->
    // decrypt -> encrypt must preserve the object and be idempotent when run twice.
    let root = std::env::temp_dir().join(format!(
        "gesta-store-cipher-{}-{}",
        std::process::id(),
        crate::support::scratch::nonce()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    let pass = "correct horse battery staple";

    let hash = {
        let conn = open_db_with_passphrase(&root, None).unwrap();
        init_schema(&conn).unwrap();
        put_object(&conn, "secret-payload-7EN").unwrap()
    };
    assert!(!store_is_encrypted(&root), "must start as plaintext");

    assert!(
        set_store_encryption(&root, pass, true).unwrap(),
        "encrypting a plaintext store changes it"
    );
    assert!(store_is_encrypted(&root));
    let file = db_path(&root);
    let bytes = std::fs::read(&file).unwrap();
    assert!(
        !bytes.starts_with(b"SQLite format 3\0"),
        "an encrypted store must not carry SQLite's header"
    );
    assert!(
        !bytes.windows(18).any(|w| w == b"secret-payload-7EN"),
        "plaintext content must not survive in an encrypted store"
    );

    let no_key = open_db_with_passphrase(&root, None)
        .unwrap_err()
        .to_string();
    assert!(
        no_key.contains(STORE_PASSPHRASE_ENV),
        "a missing passphrase must name the environment variable: {no_key}"
    );
    let wrong = open_db_with_passphrase(&root, Some("wrong"))
        .unwrap_err()
        .to_string();
    assert!(
        wrong.contains(STORE_PASSPHRASE_ENV),
        "a wrong passphrase must name the environment variable: {wrong}"
    );

    let conn = open_db_with_passphrase(&root, Some(pass)).unwrap();
    let body = get_object_bytes(&conn, &hash).unwrap();
    assert_eq!(body, b"secret-payload-7EN");
    drop(conn);
    let ro = open_db_read_only_with_passphrase(&root, Some(pass)).unwrap();
    let n: i64 = ro
        .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
    drop(ro);

    assert!(
        !set_store_encryption(&root, pass, true).unwrap(),
        "encrypting an already encrypted store is a no-op"
    );
    assert!(
        set_store_encryption(&root, pass, false).unwrap(),
        "decrypting changes the file back"
    );
    assert!(!store_is_encrypted(&root));
    assert!(
        std::fs::read(&file)
            .unwrap()
            .starts_with(b"SQLite format 3\0"),
        "a decrypted store is a normal SQLite file again"
    );
    assert!(
        !set_store_encryption(&root, pass, false).unwrap(),
        "decrypting a plaintext store is a no-op"
    );
    assert!(set_store_encryption(&root, "different pass", true).unwrap());
    let conn = open_db_with_passphrase(&root, Some("different pass")).unwrap();
    assert_eq!(
        get_object_bytes(&conn, &hash).unwrap(),
        b"secret-payload-7EN"
    );
    drop(conn);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_encrypted_store_seals_the_chunk_files_beside_it() {
    // The database is not the whole store: a body over 64 KiB lives in `.gesta/chunks`, and the
    // file name is its hash, so plaintext there is a plaintext copy of the repository next to a
    // database that calls itself encrypted. Encrypting the store must seal those files too, seal
    // new ones written while encrypted, and peel them back on decrypt.
    const MARKER: &[u8] = b"chunk-secret-marker-7EN";
    let root = std::env::temp_dir().join(format!("gesta-sealed-chunks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    let pass = "chunk pass 9";
    let body: Vec<u8> = MARKER.iter().copied().cycle().take(200 * 1024).collect();
    let body2: Vec<u8> = MARKER
        .iter()
        .copied()
        .rev()
        .cycle()
        .take(150 * 1024)
        .collect();

    let conn = open_db_with_passphrase(&root, None).unwrap();
    init_schema(&conn).unwrap();
    let hash = put_object_bytes(&conn, &body).unwrap();
    drop(conn);

    let chunk_files = |root: &std::path::Path| -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        if let Ok(top) = std::fs::read_dir(chunks::dir(root)) {
            for d1 in top.flatten() {
                if let Ok(inner) = std::fs::read_dir(d1.path()) {
                    out.extend(inner.flatten().map(|f| f.path()));
                }
            }
        }
        out
    };
    let files = chunk_files(&root);
    assert!(!files.is_empty(), "a 200 KiB body must land in chunk files");
    assert!(
        files
            .iter()
            .all(|f| !sealed::is_sealed(&std::fs::read(f).unwrap())),
        "a plaintext store keeps its chunk files in the clear"
    );

    set_store_encryption(&root, pass, true).unwrap();
    let files = chunk_files(&root);
    assert!(!files.is_empty());
    for f in &files {
        let bytes = std::fs::read(f).unwrap();
        assert!(
            sealed::is_sealed(&bytes),
            "chunk file {f:?} must be sealed once the store is encrypted"
        );
        assert!(
            !bytes.windows(MARKER.len()).any(|w| w == MARKER),
            "chunk file {f:?} must not hold plaintext"
        );
    }

    std::env::set_var(STORE_PASSPHRASE_ENV, pass);
    let conn = open_db_with_passphrase(&root, Some(pass)).unwrap();
    assert_eq!(get_object_bytes(&conn, &hash).unwrap(), body);
    let hash2 = put_object_bytes(&conn, &body2).unwrap();
    drop(conn);
    for f in chunk_files(&root) {
        assert!(
            sealed::is_sealed(&std::fs::read(&f).unwrap()),
            "a chunk written to an encrypted store must be sealed: {f:?}"
        );
    }

    set_store_encryption(&root, pass, false).unwrap();
    std::env::remove_var(STORE_PASSPHRASE_ENV);
    for f in chunk_files(&root) {
        let bytes = std::fs::read(&f).unwrap();
        assert!(
            !sealed::is_sealed(&bytes),
            "decrypting the store must peel the chunk files back: {f:?}"
        );
    }
    let conn = open_db_with_passphrase(&root, None).unwrap();
    assert_eq!(get_object_bytes(&conn, &hash).unwrap(), body);
    assert_eq!(get_object_bytes(&conn, &hash2).unwrap(), body2);
    drop(conn);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_large_binary_edit_is_stored_as_a_chunk_delta() {
    // A 200 KiB incompressible-ish body, then the same body with 100 bytes changed: the second
    // version shares almost every chunk byte with the first. Without a delta it costs a fresh
    // chunk; the delta should cost the edit.
    let conn = mem_db();
    let mut v1 = vec![0u8; 200 * 1024];
    let mut x: u64 = 0x1234_5678_9abc_def0;
    for b in v1.iter_mut() {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (x >> 33) as u8;
    }
    let h1 = put_object_bytes_for_against(&conn, &v1, None, None, None).unwrap();
    let mut v2 = v1.clone();
    for b in &mut v2[50_000..50_100] {
        *b ^= 0xff;
    }
    let h2 = put_object_bytes_for_against(&conn, &v2, None, None, Some(&h1)).unwrap();

    let deltas: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE delta_base IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        deltas > 0,
        "the edit must be stored as a delta chunk, not a fresh copy"
    );
    assert_eq!(
        get_object_bytes(&conn, &h1).unwrap(),
        v1,
        "v1 reads back byte for byte"
    );
    assert_eq!(
        get_object_bytes(&conn, &h2).unwrap(),
        v2,
        "v2 reads back byte for byte"
    );

    let stored: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(chunk_data)), 0) FROM chunks",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        stored < (v1.len() as i64) * 3 / 2,
        "a delta chunk must keep the second version from costing a whole copy: {stored} stored for {} bytes",
        v1.len()
    );
}

#[test]
fn a_corrupt_chunk_delta_is_refused() {
    let conn = mem_db();
    let mut v1 = vec![0u8; 150 * 1024];
    let mut x: u64 = 0xfeed_face_cafe_beef;
    for b in v1.iter_mut() {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (x >> 33) as u8;
    }
    let h1 = put_object_bytes_for_against(&conn, &v1, None, None, None).unwrap();
    let mut v2 = v1.clone();
    for b in &mut v2[70_000..70_050] {
        *b ^= 0xff;
    }
    let h2 = put_object_bytes_for_against(&conn, &v2, None, None, Some(&h1)).unwrap();

    // A corrupted delta must be reported, never resolved into bytes that pass as the object.
    conn.execute(
        "UPDATE chunks SET chunk_data = zeroblob(LENGTH(chunk_data)) WHERE delta_base IS NOT NULL",
        [],
    )
    .unwrap();
    assert!(
        get_object_bytes(&conn, &h2).is_err(),
        "a zeroed delta must not read back as the object"
    );
}

#[test]
fn a_chunk_delta_base_survives_gc() {
    // A base chunk is kept only by `chunks.delta_base` once no object references it directly.
    // If `gc` drops it, the live chunk stops resolving.
    let conn = mem_db();
    let mut v1 = vec![0u8; 120 * 1024];
    let mut x: u64 = 0x0bad_c0de_1234_5678;
    for b in v1.iter_mut() {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (x >> 33) as u8;
    }
    let h1 = put_object_bytes_for_against(&conn, &v1, None, None, None).unwrap();
    let mut v2 = v1.clone();
    for b in &mut v2[60_000..60_040] {
        *b ^= 0xff;
    }
    let h2 = put_object_bytes_for_against(&conn, &v2, None, None, Some(&h1)).unwrap();

    // Remove the first object's rows so its chunks are only reachable through the delta chain.
    conn.execute("DELETE FROM file_chunks WHERE object_hash = ?1", [&h1])
        .unwrap();
    conn.execute("DELETE FROM objects WHERE hash = ?1", [&h1])
        .unwrap();
    // Keep the second object alive so `gc` has a reason to keep its chunks.
    conn.execute(
        "INSERT INTO snapshot_objects(path, hash) VALUES('live.bin', ?1)",
        [&h2],
    )
    .unwrap();
    crate::store::gc(&conn).unwrap();

    assert_eq!(
        get_object_bytes(&conn, &h2).unwrap(),
        v2,
        "the delta chunk still has to resolve after gc"
    );
}
