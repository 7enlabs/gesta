//! Handlers for remotes, integrity checks, statistics and ignore rules.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use crate::repo;
use crate::store::{
    ancestors, branch_head, current_branch, delta_stats, init_schema, object_store_bytes, open_db,
    set_state,
};
use crate::support::ops;
use crate::transport::auth;
use crate::transport::http;
use crate::transport::remote;
use crate::{bad, now, open_repo, repo_dir, ZResult};

use crate::cli::transfer::pick_main_from_listing;

// remotes.

pub fn cmd_remote_add(
    name: &str,
    url: &str,
    token: Option<&str>,
    pin: Option<&str>,
) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    if let Some(p) = pin {
        // Reject a malformed pin now, not on the first push over a network.
        #[cfg(feature = "tls")]
        crate::transport::tls::client_config(Some(p))?;
        #[cfg(not(feature = "tls"))]
        let _ = p;
    }
    // The token is never written here (#201). `remotes.token` used to hold it in clear, and the
    // store is what `backup` copies, so the credential went with every copy of the repository.
    let stored = match token {
        Some(t) => {
            // The encrypted store, when there is a passphrase to open it with. Without one, saying
            // where the token has to come from is better than writing it somewhere everyone can read.
            match crate::support::secrets::SecretStore::from_env() {
                Ok(store) => {
                    store.put(&crate::support::secrets::remote_entry_name(name), t)?;
                    "the encrypted secret store"
                }
                Err(_) => {
                    return Err(bad(format!(
                        "no passphrase for the secret store, so {} has nowhere safe to go. \
                         Run `gesta secret init` to set one, or pass the token at push time as \
                         {}=... ; nothing was written.",
                        crate::support::secrets::env_name_for_remote(name),
                        crate::support::secrets::env_name_for_remote(name)
                    )))
                }
            }
        }
        None => "",
    };
    conn.execute(
        "INSERT INTO remotes(name, url, token, pin) VALUES(?1, ?2, NULL, ?3)
         ON CONFLICT(name) DO UPDATE SET url = excluded.url,
                                         token = NULL,
                                         pin = COALESCE(excluded.pin, remotes.pin)",
        rusqlite::params![name, url, pin],
    )?;
    println!("remote {} -> {}", name, url);
    if url.starts_with("https://") {
        println!("transport: TLS");
    }
    if !stored.is_empty() {
        println!("token stored in {}", stored);
    }
    if pin.is_some() {
        println!("certificate pin stored in the repository database");
    }
    Ok(())
}

/// Pin saved for this remote, if any.
pub(super) fn remote_pin(conn: &rusqlite::Connection, name: &str) -> ZResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT pin FROM remotes WHERE name = ?1",
            rusqlite::params![name],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// `remote list --json`: one array, one object per remote.
///
/// The contract in `bench/json-contract.json` had `<not json>` recorded for this command, which is a
/// defect written down as a promise: refusing `--json` is defensible, recording the refusal as the
/// documented shape is not. A list of names and URLs is the easiest document in the tool, so it has one.
pub fn cmd_remote_list_json() -> ZResult<()> {
    use crate::cli::jsonutil::emit;
    use crate::support::json::Json;
    let (_root, conn) = open_repo()?;
    let mut stmt = conn.prepare("SELECT name, url, pin FROM remotes ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (name, url, pin) = row?;
        out.push(Json::obj(vec![
            ("name", Json::str(name)),
            ("url", Json::str(url)),
            ("pin", pin.map(Json::str).unwrap_or(Json::Null)),
        ]));
    }
    emit(Json::arr(out));
    Ok(())
}
pub fn cmd_remote_list() -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let all: Vec<(String, String, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT name, url, pin FROM remotes ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if all.is_empty() {
        println!("no remotes configured");
    }
    // A store that still holds a plaintext token is the state #201 created, and the one thing a
    // reader has to be told about: everything else here is expected to be clean.
    let stale: Vec<String> = {
        let mut stmt =
            conn.prepare("SELECT name FROM remotes WHERE token IS NOT NULL ORDER BY name")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (n, u, pin) in all {
        match pin {
            Some(p) => println!("{:<10} {} (pin {}...)", n, u, &p[..p.len().min(12)]),
            None => println!("{:<10} {}", n, u),
        }
    }
    if !stale.is_empty() {
        // Named, not silent. The token is in a file that `backup` copies and that anyone with the
        // repository can read, and it is no longer used - so leaving it is purely a leak.
        println!();
        println!(
            "{} remote(s) still hold a plaintext token in the repository database: {}",
            stale.len(),
            stale.join(", ")
        );
        println!(
            "it is not used any more (see #201). Run `gesta remote token clear <name>` to erase it, \
             then set GESTA_REMOTE_TOKEN_<NAME> or a secret-store entry to push."
        );
    }
    Ok(())
}

/// Erase a plaintext token that a store built before #201 still carries.
///
/// Nothing reads the column any more, so the only thing left to do with a value in it is destroy it.
/// Separate from `remote add` on purpose: `add` needs a token to store, and this one needs the
/// absence of a token, which is the direction a migration goes.
pub fn cmd_remote_token_clear(name: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let had: Option<String> = conn
        .query_row(
            "SELECT token FROM remotes WHERE name = ?1",
            rusqlite::params![name],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    match had {
        None => println!("no token stored for {}", name),
        Some(_) => {
            conn.execute(
                "UPDATE remotes SET token = NULL WHERE name = ?1",
                rusqlite::params![name],
            )?;
            // `VACUUM` is the step that actually removes the bytes, not a tidy-up.
            //
            // The store runs in WAL mode, so an `UPDATE ... SET token = NULL` writes the NULL into
            // the `-wal` and leaves the old record in the main file. Measured: without this line the
            // marker is still readable in `.gesta/`, and the test below fails on exactly that. A
            // figure I took earlier with the `sqlite3` shell said the opposite and I nearly wrote it
            // down - that process had exited, and closing a connection checkpoints and rewrites the
            // page. The same statement through this connection, without a checkpoint, leaves the
            // credential on disk.
            crate::store::vacuum(&conn)?;
            println!(
                "cleared the plaintext token for {} and vacuumed the database",
                name
            );
        }
    }
    Ok(())
}

pub(super) fn remote_url(conn: &rusqlite::Connection, name: &str) -> ZResult<String> {
    conn.query_row(
        "SELECT url FROM remotes WHERE name = ?1",
        rusqlite::params![name],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .ok_or_else(|| bad(format!("no such remote: {}", name)))
}

/// The token for a remote, in the order `docs/credentials.md` states: encrypted store, then the
/// environment, then nowhere (#201).
///
/// The database used to be the answer, and it is not one of the three: `remotes.token` held the
/// credential in clear, and the store is what a backup copy carries - so `remote add --token` put a
/// key into every copy of `.gesta` and every `backup` file, while the doc promised "a repository can
/// be shared, pushed, or copied without carrying a key". The column is no longer read. If a store
/// still has one, `remote list` says so and `remote token migrate` moves it and clears it.
///
/// The encrypted store needs a passphrase and a CI job does not have one, so the environment is
/// checked too: `GESTA_REMOTE_TOKEN_<NAME>`, upper-cased with anything that is not a letter or digit
/// turned into `_`. That is how a build pushes without a passphrase and without a key on disk.
pub(super) fn remote_token(conn: &rusqlite::Connection, name: &str) -> ZResult<Option<String>> {
    if let Some(v) = crate::support::secrets::env_for_remote(name) {
        return Ok(Some(v));
    }
    if let Ok(store) = crate::support::secrets::SecretStore::from_env() {
        if let Some(v) = store
            .load()?
            .get(&crate::support::secrets::remote_entry_name(name))
            .cloned()
        {
            return Ok(Some(v));
        }
    }
    // The column is read only to say it exists, never to use it - that is the whole of #201. A
    // caller that gets `None` here refuses with "no token for this remote, set ... or run ...", so a
    // leftover plaintext value turns into a complaint rather than a silent success.
    let _stale: Option<String> = conn
        .query_row(
            "SELECT token FROM remotes WHERE name = ?1",
            rusqlite::params![name],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(None)
}

/// The JSON view must carry every author: it is the documented way to see the full list, and a
/// silently cut list is worse than a long one.
///
/// #210: the text limit used to be applied with `authors.truncate(20)` before the `if json`
/// branch, so `--json` was cut to 20 as well while the text output pointed callers at `--json`
/// for the full list.
fn authors_for_json(authors: &[(String, String)]) -> Vec<(String, String)> {
    authors.to_vec()
}

/// The text view prints at most 20 entries so a wide bundle stays readable.
///
/// Returns the entries that fit rather than mutating in place: a test can assert on what would be
/// printed without capturing stdout, and the caller keeps its full list for the "and N more" line.
fn truncate_for_text(authors: Vec<(String, String)>) -> Vec<(String, String)> {
    const TEXT_LIMIT: usize = 20;
    authors.into_iter().take(TEXT_LIMIT).collect()
}

/// Say what a push would carry, without sending anything.
///
/// Pushing is the moment content leaves the machine, and until now the only way to learn what went
/// was to push and then look. A changeset carries an author string, an address in practice, so a
/// bundle handed to somebody else's server discloses who wrote what even when the file content is
/// unremarkable. Reporting the payload first turns that from something found out afterwards into
/// something decided.
pub fn cmd_inspect(
    remote_name: &str,
    branch: &str,
    json: bool,
    check_identity: bool,
) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let url = remote_url(&conn, remote_name)?;

    // Only a local remote can be asked what it already holds without inventing an answer. For a
    // served or object-store remote the payload is reported as an estimate over the whole branch,
    // which is exactly what a first push sends and the case most worth looking at.
    let known = if url.starts_with("s3://") || http::is_http_url(&url) {
        None
    } else {
        let path = remote::resolve_remote(&url);
        if crate::repo_dir(&path).is_dir() {
            let remote_conn = open_db(&path)?;
            match branch_head(&remote_conn, branch) {
                Ok(Some(h)) => Some(
                    ancestors(&remote_conn, &h)?
                        .into_iter()
                        .collect::<HashSet<String>>(),
                ),
                _ => Some(HashSet::new()),
            }
        } else {
            Some(HashSet::new())
        }
    };

    let empty = HashSet::new();
    let bundle = remote::build_bundle(&conn, branch, known.as_ref().unwrap_or(&empty))?;
    let wire = bundle.encode()?;

    let authors: Vec<(String, String)> = bundle
        .changesets
        .iter()
        .map(|c| (c.id.clone(), c.author.clone()))
        .collect();
    // An author that carries an address or an angle bracket is the part that names a person.
    let identity: Vec<(String, String)> = authors
        .iter()
        .filter(|(_, a)| a.contains('@') || a.contains('<'))
        .cloned()
        .collect();
    let largest = bundle
        .objects
        .iter()
        .map(|(_, c)| c.len())
        .max()
        .unwrap_or(0);
    let estimated = known.is_none();

    if json {
        // #210. The JSON list is the documented way to see every author, so it must not be cut.
        // The 20-entry limit belongs to the text view, where it keeps a wide bundle readable.
        let items = authors_for_json(&authors)
            .into_iter()
            .map(|(id, author)| {
                crate::support::json::Json::obj(vec![
                    ("changeset", crate::support::json::Json::str(id)),
                    ("author", crate::support::json::Json::str(author)),
                ])
            })
            .collect();
        crate::cli::emit_object(vec![
            (
                "remote",
                crate::support::json::Json::str(remote_name.to_string()),
            ),
            (
                "branch",
                crate::support::json::Json::str(branch.to_string()),
            ),
            ("url", crate::support::json::Json::str(url.clone())),
            (
                "changesets",
                crate::support::json::Json::int(bundle.changesets.len() as i64),
            ),
            (
                "objects",
                crate::support::json::Json::int(bundle.objects.len() as i64),
            ),
            ("bytes", crate::support::json::Json::int(wire.len() as i64)),
            (
                "largest_object",
                crate::support::json::Json::int(largest as i64),
            ),
            (
                "author_identities",
                crate::support::json::Json::int(identity.len() as i64),
            ),
            ("estimated", crate::support::json::Json::Bool(estimated)),
            ("authors", crate::support::json::Json::Arr(items)),
        ]);
    } else {
        println!("push from {} to {}", branch, remote_name);
        println!("  url          {}", url);
        if estimated {
            println!("  estimate     the whole branch, because this remote cannot be asked");
        }
        println!("  changesets   {}", bundle.changesets.len());
        println!("  objects      {}", bundle.objects.len());
        println!("  payload      {} bytes", wire.len());
        println!("  largest      {} bytes", largest);
        if authors.is_empty() {
            println!("  nothing to send");
        }
        let shown = truncate_for_text(authors.clone());
        for (id, author) in &shown {
            println!("  {}  {}", id, author);
        }
        if bundle.changesets.len() > shown.len() {
            println!(
                "  ... and {} more changeset(s); `--json` lists every author",
                bundle.changesets.len() - shown.len()
            );
        }
        if identity.is_empty() {
            println!("  author identities: none");
        } else {
            println!(
                "  author identities: {} changeset(s) carry one, readable by whoever holds the \
                 remote",
                identity.len()
            );
        }
    }

    if check_identity && !identity.is_empty() {
        // A refusal here is a policy the caller asked for, not a broken payload, so it carries the
        // same code a bad invocation does: the command was asked to do something it will not do.
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Usage,
            format!(
                "{} changeset(s) carry an author identity in the payload",
                identity.len()
            ),
        )));
    }
    Ok(())
}

// Push, pull and clone live in `cli/transfer.rs` (#379).

// fsck / stats / ignore.

/// Remove unreachable objects and vacuum the database.
/// Objects that survive only because a committed changeset names them, with no ref able to reach them.
///
/// `gc` and `fsck` answer "reachable" differently on purpose and the difference is invisible:
/// `store::gc` keeps every `status='committed'` changeset, while `orphan_objects_query` asks only
/// whether some row mentions the hash. After a branch is deleted both say the same thing - nothing to
/// reclaim - and neither says there are bytes nobody can reach. That is the number this counts.
///
/// It reports; it does not delete. Deleting would turn a durable-history policy into a data-loss one
/// without the user choosing it.
pub(crate) fn unreachable_but_kept(conn: &rusqlite::Connection) -> ZResult<(i64, i64)> {
    // Every hash a live ref can reach: each branch head, its ancestors, and the trees of both.
    //
    // The parent map is read once for every ref. The earlier shape called `ancestors` per branch and
    // per tag, and each of those reads the whole parent table: a store with 40 branches paid 40 full
    // scans to answer one question. `walk_from` answers each ref against the map already in hand.
    //
    // Trees are shared between branches far more often than not - a branch that diverged yesterday
    // still has the same tree at every changeset below the fork - so the tree of each changeset is
    // read once and reused. Without this the fork point's rows were read once per branch.
    let parents = crate::store::parent_map_for(conn)?;
    let mut live: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut trees: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut heads: Vec<String> = Vec::new();

    let mut stmt = conn.prepare("SELECT name FROM branches")?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for name in &names {
        if let Ok(Some(h)) = crate::store::branch_head(conn, name) {
            heads.push(h);
        }
    }
    // Tags are refs too.
    let mut stmt = conn.prepare("SELECT changeset_id FROM tags")?;
    heads.extend(
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    );

    for head in &heads {
        for cs in crate::store::walk_from(&parents, head) {
            if let std::collections::hash_map::Entry::Vacant(slot) = trees.entry(cs.clone()) {
                let hashes = crate::store::tree_at(conn, &cs)?
                    .into_iter()
                    .map(|(_, hash)| hash)
                    .collect();
                slot.insert(hashes);
            }
            for hash in &trees[&cs] {
                live.insert(hash.clone());
            }
            live.insert(cs);
        }
    }

    let mut stmt = conn.prepare("SELECT hash, COALESCE(size,0) FROM objects")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let mut count = 0i64;
    let mut bytes = 0i64;
    for row in rows {
        let (hash, size) = row?;
        if !live.contains(&hash) {
            count += 1;
            bytes += size;
        }
    }
    Ok((count, bytes))
}

pub fn cmd_gc(inline: bool) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let deleted = crate::store::gc(&conn)?;
    // The large profile keeps the two expensive phases out of the foreground. Packing reads every
    // loose object and vacuum rewrites the whole database; on a million-file store that is minutes
    // of work nobody asked for at the end of a routine cleanup, which is why the profile exists as
    // one switch instead of ten settings. `--inline` asks for the whole job anyway.
    let large = crate::store::profile_is_large(&conn)? && !inline;
    if large {
        println!(
            "gc: removed {deleted} unreachable object(s); the large profile leaves packing and \
             vacuum to a separate run (`gc --inline` does both now)"
        );
        return Ok(());
    }
    // Grouping runs after the removal, so a group never holds an object that gc just deleted.
    let (groups, moved) = crate::store::pack::repack(&conn)?;
    let (g_all, packed_bytes, raw_bytes) = crate::store::pack::group_stats(&conn)?;
    // Vacuum once, after everything that writes has finished. `gc` used to vacuum inside itself,
    // before the group existed, so the file grew while the command reported a reclaim.
    crate::store::vacuum(&conn)?;
    // Bundle cache files are regenerated from the store; they are not history. Removing them here
    // keeps a repository that has been cloned many times from growing a second copy of its history
    // under `.gesta/bundles/`.
    let bundles = crate::repo_dir(&root).join("bundles");
    if let Ok(entries) = std::fs::read_dir(&bundles) {
        for entry in entries.flatten() {
            // A `.lock` belongs to the single-flight build, not to the cache. Removing one while
            // another process holds it lets the next request create a second lock and build beside
            // the first, which is the duplicate this mechanism exists to stop.
            if entry.path().extension().is_some_and(|ext| ext == "lock") {
                continue;
            }
            let _ = std::fs::remove_file(entry.path());
        }
    }
    println!(
        "gc: removed {} unreachable object(s), database vacuumed",
        deleted
    );
    // "0 removed" after deleting a branch reads like a bug, and it is not: a committed changeset
    // stays in the store whether or not a branch still names it, which is what makes history
    // durable. Measured on a store with 300 commits on main and 100 on a branch that was then
    // deleted: `gc` reported 0 removed and 400 objects before and after, because every one of them
    // is still `status = 'committed'`. Saying where the boundary is beats letting the reader guess.
    if deleted == 0 {
        println!(
            "gc: a committed change is kept whether or not a branch still points at it, so deleting \n    a branch frees nothing and there is no command that reclaims it today; `fsck --prune` \n    removes only objects no committed change names, which after a delete is none of them"
        );
        // The number the message above only implies. Named separately because "there is no command"
        // is a fact about the tool, while "1 object, 4,194,304 byte(s)" is a fact about this store,
        // and the second one is what a person deciding whether to care needs.
        match unreachable_but_kept(&conn) {
            Ok((n, bytes)) if n > 0 => {
                println!(
                    "gc: {} object(s), {} byte(s) can no longer be reached from any branch or tag; \
                     they are kept because their changeset is committed",
                    n, bytes
                );
            }
            Ok(_) => {}
            // A count that cannot be computed must not read as "nothing stranded". The first version
            // of this used `if let Ok(..)`, so a wrong column name printed nothing and looked like a
            // clean store rather than a broken query.
            Err(e) => println!("gc: could not count objects kept without a ref: {}", e),
        }
    }
    if groups > 0 {
        println!(
            "gc: grouped {} object(s) into {} new group(s); {} object(s) now share {} group(s)",
            moved, groups, raw_bytes, g_all
        );
        if packed_bytes > 0 {
            println!(
                "gc: the grouped streams take {} byte(s) in total",
                packed_bytes
            );
        }
    }
    Ok(())
}

/// Every object nothing references - the exact set `fsck` reports and `fsck --prune` deletes.
///
/// One function for both, because they must agree: the count is what tells the user whether `--prune`
/// will do anything, and a delete whose predicate drifted from the count would remove something the
/// report called reachable. `stash_files` is included only when the table is present, the way `gc`
/// guards it, since a database from an older build has no such table and naming it fails the whole
/// query with "no such table" (#434).
pub(crate) fn orphan_objects_query(conn: &rusqlite::Connection) -> ZResult<String> {
    let has_stash = crate::store::table_exists(conn, "stash_files")?;
    let stash_clause = if has_stash {
        " AND NOT EXISTS (SELECT 1 FROM stash_files sf WHERE sf.hash = o.hash)"
    } else {
        ""
    };
    // Every reachability test goes through the object's own id, not its hash.
    //
    // `changeset_files` and `file_versions` are views over `*_bin` tables that store numeric ids, so a
    // question asked in hash terms has to join `objects` for each candidate before it can compare.
    // That is the shape this query had, and `EXPLAIN QUERY PLAN` says what it cost: `SCAN cf` and
    // `SCAN so` inside a correlated subquery, once per object. On the 97,390-path Linux import that is
    // 96,728 objects x 97,399 rows x 2, and measured: `fsck` took **3,085 s**.
    //
    // The three indexes that make this cheap have existed since #335 (`idx_cf_new`, `idx_cf_old`,
    // `idx_fv_hash`, on the numeric columns). The hash-shaped query could not use them; the id-shaped
    // one does. Measured on the same store after the rewrite: **0.05 s**, and the plan reads
    // `SEARCH cf USING COVERING INDEX idx_cf_new`.
    //
    // Two subqueries instead of `new_hash = ? OR old_hash = ?` is not a style choice: an `OR` across
    // two columns cannot be served by one index, so the OR form scanned the table even in id terms.
    Ok(format!(
        "SELECT o.hash FROM objects o WHERE NOT EXISTS (
            SELECT 1 FROM changeset_files_bin cf WHERE cf.new_id = o.id
         ) AND NOT EXISTS (
            SELECT 1 FROM changeset_files_bin cf WHERE cf.old_id = o.id
         ) AND NOT EXISTS (
            SELECT 1 FROM file_versions_bin fv WHERE fv.hash_id = o.id
         ) AND NOT EXISTS (
            SELECT 1 FROM snapshot_objects so WHERE so.hash = o.hash
         ){}",
        stash_clause
    ))
}

pub fn cmd_fsck(prune: bool, worktree: bool, verify: bool) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let mut problems = 0usize;
    // Deleting is irreversible, so it may not ride on a check that never read the content. The cheap
    // pass proves every referenced object is present; it cannot prove the bytes are the bytes.
    if prune && !verify {
        return Err(bad(
            "fsck --prune needs --verify: the cheap pass proves an object is present, not that its \
             content still matches its name, and deleting on that evidence can throw away the only \
             copy of what a corrupted object was supposed to hold"
            .to_string(),
        ));
    }

    // Every changeset_file must point at objects that exist.
    let refs: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT changeset_id, path, old_hash, new_hash FROM changeset_files ORDER BY changeset_id, path",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    // Existence only, and by hash, not by reading the object.
    //
    // This loop used `get_object_bytes`, which re-hashes the content of every object it returns
    // (`object::the_name_matches_the_bytes`). That turned a presence check into a full verification
    // of the store, done twice, and it was the entire cost of `fsck`: measured on 20,000 objects,
    // 8,214 ms with the read and 4 ms for the same question asked in SQL.
    //
    // The other reason is that the two questions are different. "Is every referenced object here"
    // is cheap and is what a person asks daily. "Does every object still hash to its name" is
    // expensive and is what `--verify` is for. Mixing them meant nobody could run the cheap one.
    let present: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("SELECT hash FROM objects")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?
    };
    for (cs, path, old, new) in &refs {
        for h in [old, new].into_iter().flatten() {
            if !present.contains(h.as_str()) {
                println!("MISSING object {} referenced by {} ({})", h, cs, path);
                problems += 1;
            }
        }
    }

    // A chunked object's row can be present while a chunk it names is gone. That is as detectable
    // as a missing object and just as fatal to a read, and the question is one SQL join, so the
    // cheap pass answers it instead of leaving it to `--verify`.
    let missing_chunks: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT fc.object_hash, fc.chunk_hash FROM file_chunks fc
             WHERE NOT EXISTS (SELECT 1 FROM chunks c WHERE c.chunk_hash = fc.chunk_hash)",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (object, chunk) in &missing_chunks {
        println!("MISSING chunk {} for object {}", chunk, object);
        problems += 1;
    }
    // A chunk row whose bytes live in a file is only half the object: the file has to be there.
    // The row is present, so the though-pass above cannot answer this, and a read would fail only
    // when someone asked for the object.
    let file_backed: Vec<String> = {
        let mut stmt =
            conn.prepare("SELECT chunk_hash FROM chunks WHERE LENGTH(chunk_data) = 0")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for chunk in &file_backed {
        if !crate::store::chunks::holds(&root, chunk) {
            println!(
                "MISSING chunk file {} has no file beside the database",
                chunk
            );
            problems += 1;
        }
    }

    // Every parent must exist.
    let parents: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT id, parent, parent2 FROM changesets")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    // A shallow clone deliberately lacks the parent of its oldest changeset. Those
    // rows are boundaries, not damage, so they are counted and reported separately
    // instead of inflating the problem count.
    let boundaries: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("SELECT changeset_id FROM shallow_roots")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?
    };

    for (id, p1, p2) in &parents {
        for p in [p1, p2].into_iter().flatten() {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM changesets WHERE id = ?1",
                    rusqlite::params![p],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                if boundaries.contains(id) {
                    continue;
                }
                println!("MISSING parent {} referenced by {}", p, id);
                problems += 1;
            }
        }
    }
    if !boundaries.is_empty() {
        println!(
            "shallow: {} changeset(s) sit at a history boundary",
            boundaries.len()
        );
    }

    // Every branch head must exist.
    let branches: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT name, head FROM branches")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, head) in &branches {
        if let Some(h) = head {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM changesets WHERE id = ?1",
                    rusqlite::params![h],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                println!("MISSING changeset {} is the head of branch {}", h, name);
                problems += 1;
            }
        }
    }

    // An object whose row says its body is beside the database, and whose file is not there, reads
    // as an empty object rather than as missing. That is the one inconsistency the sidecar adds, and
    // it has to be reported by name or the object is lost quietly.
    {
        let outside: Vec<String> = {
            let mut stmt = conn.prepare("SELECT hash FROM objects WHERE sidecar = 1")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut gone = 0usize;
        for h in &outside {
            if !crate::store::sidecar::holds(&root, h) {
                if gone < 3 {
                    println!("MISSING object {} is marked sidecar and has no file", h);
                }
                gone += 1;
            }
        }
        if gone > 0 {
            println!(
                "MISSING {} of {} sidecar object(s) have no file beside the database",
                gone,
                outside.len()
            );
            problems += 1;
        }
    }

    // The maintained tree must equal a rebuild from history. This is the check
    // that makes the derived table safe: a writer that moved a head without
    // refreshing it would make `status` silently report committed files as
    // changed, and nothing else in the program would notice.
    let branches_with_heads: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT name, head FROM branches WHERE head IS NOT NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, head) in &branches_with_heads {
        // Compare as sets of (path, hash). The row counts alone cannot tell a
        // stale tree from a fresh one: one row against one row with a different
        // hash is exactly the drift this is looking for.
        let rebuilt = crate::store::tree_at(&conn, head)?;
        let mut stored: Vec<(String, String)> = {
            let mut stmt =
                conn.prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1 ORDER BY path")?;
            let rows = stmt.query_map(rusqlite::params![name], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        stored.sort();
        let mut expected = rebuilt.clone();
        expected.sort();
        if stored != expected {
            // Set difference, not `Vec::contains`. The lists are sorted, so a linear scan per element
            // is quadratic: on the 97,390-path Linux import that is 19.0 billion comparisons, and it
            // made `fsck` run past fourteen minutes on a store the tree change had made cheap to
            // build. Measured after this rewrite: 0.9 s for the same store.
            //
            // The report still walks `expected` and `stored` in their existing order, so the messages
            // name the same paths in the same order as before; only the membership test changed.
            let stored_set: std::collections::HashSet<&(String, String)> = stored.iter().collect();
            let expected_set: std::collections::HashSet<&(String, String)> =
                expected.iter().collect();
            let missing: Vec<&(String, String)> = expected
                .iter()
                .filter(|e| !stored_set.contains(e))
                .collect();
            let extra: Vec<&(String, String)> = stored
                .iter()
                .filter(|s| !expected_set.contains(s))
                .collect();
            println!(
                "STALE tree for branch {}: {} row(s) stored, {} in history ({} missing, {} extra)",
                name,
                stored.len(),
                expected.len(),
                missing.len(),
                extra.len()
            );
            for (p, h) in missing.iter().take(3) {
                println!("  missing {} {}", p, &h[..h.len().min(12)]);
            }
            for (p, h) in extra.iter().take(3) {
                println!("  extra   {} {}", p, &h[..h.len().min(12)]);
            }
            problems += 1;
        }
    }

    // The working tree is state too, and this is the check that catches data loss: if the
    // head names a file the disk does not have, the repository and the folder disagree and
    // nothing else says so. A broken undo went unnoticed exactly here.
    if worktree {
        let current = crate::store::current_branch(&conn)?;
        let scope = crate::store::sparse::SparseScope::load(&conn)?;
        for (name, head) in &branches_with_heads {
            if name != &current {
                continue;
            }
            let expected = crate::store::tree_at(&conn, head)?;
            for (path, hash) in &expected {
                // A sparse checkout leaves paths out on purpose, so their absence is
                // correct rather than damage.
                if !scope.is_empty() && !scope.contains(path) {
                    continue;
                }
                match std::fs::read(root.join(path)) {
                    Ok(bytes) => {
                        // Raw bytes. The head's hash came from `hash_bytes`, so hashing the lossy
                        // string here reported every binary file as differing from the head: an
                        // image always "differs", and fsck cried wolf about content that was fine.
                        let got = crate::store::hash_bytes(&bytes);
                        if got != *hash {
                            println!(
                                "WORKTREE {} differs from the head (disk {}..., history {}...)",
                                path,
                                &got[..got.len().min(12)],
                                &hash[..hash.len().min(12)]
                            );
                            problems += 1;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        println!("WORKTREE {} is in the head but missing from disk", path);
                        problems += 1;
                    }
                    Err(e) => {
                        println!("WORKTREE {} cannot be read: {}", path, e);
                        problems += 1;
                    }
                }
            }

            // A path the repository has tracked before and that the head still names is
            // caught above. A path the head does not name but which lingers on disk is left
            // alone, because an untracked file belongs to the user.
        }
    }

    // Every stored object must hash to the name it is stored under (#335).
    //
    // `objects.hash` was trusted as an identifier and never re-derived, so replacing an object's bytes
    // left the row, the changeset, the signature and every reader untouched: `show`, `verify`, `fsck`
    // and `checkout` all reported success while serving altered content. Git catches the same
    // corruption immediately because a name *is* the hash of the content; gesta stored a claim and
    // never checked it.
    //
    // `get_object_bytes`, not a raw column read: it is the path every reader takes, and it resolves
    // deltas, packed groups and compression. Checking the column directly would test a different
    // thing from what `checkout` serves, and would false-positive on a delta object whose stored body
    // is a set of line operations rather than the file.
    //
    // Bounded cost: one decompress and one hash per object. On this machine that is 1.2 ms per object
    // for text of a few hundred bytes, so a 100,000 object store adds roughly two minutes to `fsck`.
    // That is the right trade for a command whose whole purpose is to answer "is this store sound",
    // and `--prune` should never run against content nobody has checked.
    let mut hashed = 0usize;
    let mut mismatched = 0usize;
    if verify {
        let mut stmt = conn.prepare("SELECT hash FROM objects ORDER BY hash")?;
        let hashes: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for hash in hashes {
            match crate::store::get_object_bytes(&conn, &hash) {
                Ok(bytes) => {
                    hashed += 1;
                    let actual = crate::store::hash_bytes(&bytes);
                    if actual != hash {
                        println!(
                            "OBJECT {} does not match its name (content hashes to {}...)",
                            hash,
                            &actual[..actual.len().min(12)]
                        );
                        problems += 1;
                        mismatched += 1;
                    }
                }
                Err(e) => {
                    // An object whose bytes cannot be read is worse than a mismatch: the row says the
                    // content exists and nothing can serve it. Reported the same way, because a caller
                    // asking whether the store is sound needs one answer, not two.
                    println!("OBJECT {} cannot be read: {}", hash, e);
                    problems += 1;
                    mismatched += 1;
                }
            }
        }
    }
    if mismatched == 0 && hashed > 0 {
        println!("all {} object(s) hash to their names", hashed);
    }

    // Objects nothing references.
    // An object named by a shallow clone's snapshot is reachable: it is the working
    // tree. Counting it as an orphan would let `--prune` delete a file that is on disk.
    //
    // A stash holds the content of uncommitted files, which by definition is in no `file_versions`
    // row. Left out of this query, "orphan" was true for every stashed object and `--prune` deleted
    // it - `stash pop` afterwards could not read it back (#434a). `gc` already treats stash as
    // reachable; this is the same rule.
    // `stash_files` is only in the reference list when the table is there. `gc` guards the same
    // lookup with `table_exists` (#434): a database created by an older build reaches this point
    // without the table, and a query that names it fails with "no such table" instead of counting
    // orphans - which is what the first version of this fix did, measured on a fresh repo.
    let prunable = orphan_objects_query(&conn)?;
    let orphans: i64 =
        conn.query_row(&format!("SELECT COUNT(*) FROM ({})", prunable), [], |r| {
            r.get(0)
        })?;

    // The operation log's bookkeeping. `integrity_problems` checks this for backups, and `fsck` used
    // to skip it entirely: a store whose `parent_op` pointed at a pruned row was reported as
    // "repository is consistent", which is the one answer a person running `fsck` must not be given
    // wrongly. The questions are two indexed SQL statements, so the cheap pass answers them.
    let dangling_ops: i64 = conn.query_row(
        "SELECT COUNT(*) FROM operations o
         WHERE o.parent_op IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM operations p WHERE p.id = o.parent_op)",
        [],
        |r| r.get(0),
    )?;
    if dangling_ops > 0 {
        println!(
            "BROKEN operation log: {} parent_op pointer(s) name a row that is not there",
            dangling_ops
        );
        problems += 1;
    }
    if let Some(floor) = conn
        .query_row(
            "SELECT value FROM repo_state WHERE key = 'ops.floor'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        match floor.parse::<i64>() {
            Ok(n) if n < 0 => {
                println!("BROKEN operation log: ops.floor is negative ({})", n);
                problems += 1;
            }
            Ok(n) => {
                let oldest: Option<i64> =
                    conn.query_row("SELECT MIN(id) FROM operations", [], |r| r.get(0))?;
                if let Some(oldest) = oldest {
                    if n >= oldest {
                        println!(
                            "BROKEN operation log: ops.floor is {} but the oldest operation still \
                             stored is {}",
                            n, oldest
                        );
                        problems += 1;
                    }
                }
            }
            Err(_) => {
                println!(
                    "BROKEN operation log: ops.floor is {:?}, which is not a number",
                    floor
                );
                problems += 1;
            }
        }
    }

    if problems == 0 {
        println!(
            "repository is consistent ({} object(s), {} orphan(s))",
            count_objects(&conn)?,
            orphans
        );
    } else {
        println!("\n{} problem(s) found", problems);
    }

    if prune && orphans > 0 {
        // One transaction: the object and its delta payload go together (#434b).
        //
        // This deleted `objects` only. An object that used to be a delta left its `deltas` row behind,
        // which is exactly the #276 state - and the next time the same content is written as a whole
        // object, every read of it fails Corrupt because the stale delta row is preferred.
        let tx = conn.unchecked_transaction()?;
        let prunable = &prunable;
        // The delta rows first: once the objects are gone the same subquery no longer names them.
        tx.execute(
            &format!("DELETE FROM deltas WHERE hash IN ({})", prunable),
            [],
        )?;
        let deleted = tx.execute(
            &format!("DELETE FROM objects WHERE hash IN ({})", prunable),
            [],
        )?;
        tx.commit()?;
        println!("pruned {} orphan object(s)", deleted);
    }

    if problems > 0 {
        return Err(bad(format!("{} integrity problem(s)", problems)));
    }
    Ok(())
}

fn count_objects(conn: &rusqlite::Connection) -> ZResult<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))?)
}

pub fn cmd_stats() -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let (raw, stored) = object_store_bytes(&conn)?;
    let objects = count_objects(&conn)?;
    let changesets: i64 = conn.query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))?;
    let versions: i64 = conn.query_row("SELECT COUNT(*) FROM file_versions", [], |r| r.get(0))?;
    let blame: i64 = conn.query_row("SELECT COUNT(*) FROM blame_ranges", [], |r| r.get(0))?;
    let branches: i64 = conn.query_row("SELECT COUNT(*) FROM branches", [], |r| r.get(0))?;
    let tags: i64 = conn.query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))?;

    // Delta payloads live in their own table, so the object table alone
    // understates the real cost and reports an absurd compression ratio. The
    // footer adds them back, which is the number a person should read.
    let (deltas, saved) = delta_stats(&conn)?;
    let delta_bytes: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(payload)), 0) FROM deltas",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let total_stored = stored + delta_bytes;
    let ratio = if raw > 0 {
        raw as f64 / total_stored.max(1) as f64
    } else {
        0.0
    };
    println!(
        "objects:     {} ({} bytes raw, {} bytes in objects plus {} in deltas = {} stored, {:.1}x)",
        objects, raw, stored, delta_bytes, total_stored, ratio
    );
    println!("changesets:  {}", changesets);
    // Which digest names this repository's objects. Worth printing because it changes what every id
    // in the output means: a SHA-256 repository's names are 64 characters, and a reader comparing
    // against `git rev-parse` output needs to know which they are looking at.
    println!(
        "format:      {}",
        match crate::store::hash_kind(&conn)? {
            crate::store::gitobj::HashKind::Sha1 => "sha1 (40 character names)",
            crate::store::gitobj::HashKind::Sha256 => "sha256 (64 character names)",
        }
    );
    println!("versions:    {}", versions);
    println!("blame rows:  {}", blame);
    println!("branches:    {}", branches);
    println!("tags:        {}", tags);

    let cache_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM worktree_cache", [], |r| r.get(0))
        .unwrap_or(0);
    println!("stat cache:  {} path(s)", cache_count);

    if deltas > 0 {
        println!(
            "deltas:      {} object(s), at most {} bytes saved against raw size",
            deltas, saved
        );
    } else {
        println!("deltas:      0");
    }

    // Objects past the inline threshold live beside the database. A figure that leaves them out
    // understates the repository by however much of it is large, and a large file is exactly where a
    // wrong total is noticed.
    let (outside, outside_bytes) = crate::store::sidecar::stats(&root);
    if outside > 0 {
        println!(
            "sidecar:     {} object(s), {} bytes beside the database",
            outside, outside_bytes
        );
    }
    Ok(())
}

/// Point a remote-tracking branch at `head`. Pull merges this branch into the
/// current one, which is how a fetched history becomes part of local work
/// without pretending the remote head is already the local head.
pub(super) fn set_tracking_branch(
    conn: &rusqlite::Connection,
    name: &str,
    head: &str,
) -> ZResult<()> {
    // The tracking namespace `<remote>/<branch>` is not reserved. A user may have their own branch
    // called `origin/main`, and the upsert here moved its head to the remote's without a word - a
    // pull silently rewriting a branch the user owns.
    //
    // Rows this function creates are marked `from_branch = 'remote'`, so an existing row with any
    // other marker is a user branch and is left alone. Refusing is the honest answer: the pull
    // cannot both keep the user's branch and track the remote under the same name.
    let existing: Option<String> = conn
        .query_row(
            "SELECT from_branch FROM branches WHERE name = ?1",
            rusqlite::params![name],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    if let Some(origin) = existing {
        if origin != "remote" {
            return Err(bad(format!(
                "refusing to update {}: a local branch of that name already exists (it came from {}), \
                 and a pull would repoint it. Rename it first, or pull into a branch with another name",
                name,
                if origin.is_empty() { "elsewhere" } else { &origin }
            )));
        }
    }
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, ?2, ?3, 'remote')
         ON CONFLICT(name) DO UPDATE SET head = excluded.head",
        rusqlite::params![name, head, now()],
    )?;
    Ok(())
}

/// Merge a fetched head into `branch` through a tracking branch.
pub(super) fn merge_fetched(
    conn: &rusqlite::Connection,
    root: &Path,
    remote_name: &str,
    branch: &str,
    remote_head: &str,
    author: &str,
) -> ZResult<bool> {
    let tracking = format!("{}/{}", remote_name, branch);
    set_tracking_branch(conn, &tracking, remote_head)?;
    let out = repo::merge_branch(conn, root, &tracking, branch, author)?;
    if !out.conflicts.is_empty() {
        eprintln!(
            "merge of {} into {} hit {} conflict(s):",
            tracking,
            branch,
            out.conflicts.len()
        );
        for c in &out.conflicts {
            eprintln!("  {} (their version saved as {}.theirs)", c, c);
        }
        return Err(bad("pull needs a manual merge"));
    }
    Ok(!out.applied.is_empty())
}

/// What the far side already has, given the head it reported.
///
/// Only the head comes back over the wire, so the rest is read from the local store: a changeset
/// this repository knows has the same ancestry wherever it lives, and `ancestors` walks parents in
/// the one place they are recorded. A head the local store has never seen - a peer ahead of us -
/// yields just that id, which is the same answer the old code gave for every push.
///
/// The head itself is in the set. A bundle excludes every id it is handed, and re-sending the head
/// is the exact waste this exists to stop.
pub(super) fn have_from_remote_head(
    conn: &Connection,
    remote_head: Option<&str>,
) -> ZResult<HashSet<String>> {
    let mut have: HashSet<String> = HashSet::new();
    let Some(head) = remote_head else {
        return Ok(have);
    };
    have.insert(head.to_string());
    // A changeset this store does not have is not an error here: the peer may be ahead, and the
    // push then sends what it has, which is what a first push to an unfamiliar branch does.
    for id in ancestors(conn, head).unwrap_or_default() {
        have.insert(id);
    }
    Ok(have)
}

/// Push over HTTP: ask the server which changesets it has, send only the rest.
pub(super) fn push_http(
    conn: &rusqlite::Connection,
    root: &Path,
    remote_name: &str,
    url: &str,
    branch: &str,
) -> ZResult<()> {
    let base = url.trim_end_matches('/');
    let token = remote_token(conn, remote_name)?;

    // What does the remote already have? Asking first keeps the upload small;
    // the server also refuses a bundle that would move its branch backwards.
    let pin = remote_pin(conn, remote_name)?;
    let (status, body) = http::request_with_pin(
        "GET",
        &format!("{}/v1/branches", base),
        None,
        token.as_deref(),
        pin.as_deref(),
    )?;
    if status == 401 || status == 403 {
        // A refused token is not a missing thing and not a damaged store: it is the one failure
        // where retrying with the same credentials will never work.
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Auth,
            format!(
                "remote {} rejected the token ({}): {}",
                remote_name,
                status,
                String::from_utf8_lossy(&body).trim()
            ),
        )));
    }
    if status != 200 {
        return Err(bad(format!(
            "remote {} answered {}: {}",
            remote_name,
            status,
            String::from_utf8_lossy(&body).trim()
        )));
    }
    // The server tells us its head for this branch and nothing else: there is no table on the far
    // side to ask. The head alone is not enough, and using it alone is what #212 was - the bundle
    // then carries the head's whole ancestry minus the head, so every push re-sent the repository.
    // A local push reads the peer's database and calls `ancestors` on it; over HTTP the same answer
    // comes from here, because a head this repository knows has the same ancestry on both sides.
    let listing = String::from_utf8_lossy(&body).to_string();
    let remote_head = listing.lines().find_map(|l| {
        let mut p = l.split('\t');
        match (p.next(), p.next()) {
            (Some(n), Some(h)) if n == branch && h != "-" => Some(h.to_string()),
            _ => None,
        }
    });

    let have = have_from_remote_head(conn, remote_head.as_deref())?;

    let bundle = remote::build_bundle(conn, branch, &have)?;
    let wire = bundle.encode()?;
    let object_count = bundle.objects.len();
    let changeset_count = bundle.changesets.len();

    let target = format!("{}/v1/bundle?branch={}", base, branch);
    // The head this bundle was computed against, sent with it. The server compares it to the branch
    // it holds before reading the body, so a push that lost a race is refused with the two heads
    // named instead of after the whole upload has been decoded and rolled back - Scion principle 5,
    // and the difference between a 409 in one round trip and one after the bytes.
    let expect = remote_head.clone().unwrap_or_else(|| "-".to_string());
    let (status, body) = http::request_with_pin_headers(
        "POST",
        &target,
        Some(&wire),
        token.as_deref(),
        pin.as_deref(),
        &[("Expect-Head", expect.as_str())],
    )?;
    if status == 409 {
        // The remote moved. Nothing about this command is wrong, which is why it is not `Usage`,
        // and the URL answered correctly, which is why it is not `Remote`.
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Conflict,
            format!(
                "push rejected by {}: {}",
                remote_name,
                String::from_utf8_lossy(&body).trim()
            ),
        )));
    }
    if status != 200 {
        return Err(bad(format!(
            "push rejected by {} ({}): {}",
            remote_name,
            status,
            String::from_utf8_lossy(&body).trim()
        )));
    }

    conn.execute(
        "INSERT INTO remote_refs(remote, branch, changeset_id, updated_at) VALUES(?1, ?2, ?3, ?4)
         ON CONFLICT(remote, branch) DO UPDATE SET changeset_id = excluded.changeset_id,
                                                   updated_at = excluded.updated_at",
        rusqlite::params![
            remote_name,
            branch,
            bundle.head.clone().unwrap_or_default(),
            now()
        ],
    )?;

    // The local repository keeps its own working tree in sync with the branch
    // it just shared, so `push` followed by `status` is clean.
    repo::materialise(conn, root, branch)?;

    println!(
        "pushed {} changeset(s), {} object(s) of {} to {} over http",
        changeset_count, object_count, branch, remote_name
    );
    Ok(())
}

/// Pull over HTTP: download the server's bundle for `branch` and merge it.
pub(super) fn pull_http(
    conn: &rusqlite::Connection,
    root: &Path,
    remote_name: &str,
    url: &str,
    branch: &str,
    author: &str,
) -> ZResult<()> {
    let base = url.trim_end_matches('/');
    let token = remote_token(conn, remote_name)?;
    let have: Vec<String> = ancestors(
        conn,
        &branch_head(conn, branch)?.unwrap_or_else(|| "none".into()),
    )
    .unwrap_or_default();
    let have: Vec<String> = if have == vec!["none".to_string()] {
        Vec::new()
    } else {
        have
    };

    let pin = remote_pin(conn, remote_name)?;
    // Stream the bundle to a temp file instead of buffering it in RAM -
    // removes the 512 MiB MAX_BODY cap on bundle downloads (P4.1).
    let bundle_tmp = std::env::temp_dir().join(bundle_temp_name(branch));
    let _ = std::fs::remove_file(&bundle_tmp);
    http::download_bundle_to_file(
        &http::bundle_stream_url(base, branch, &have),
        token.as_deref(),
        pin.as_deref(),
        &bundle_tmp,
    )?;
    let tx = conn.unchecked_transaction()?;
    let bundle = remote::Bundle::decode_stream(
        std::fs::File::open(&bundle_tmp)
            .map_err(|e| bad(format!("cannot open bundle temp file: {e}")))?,
        &tx,
    )?;
    tx.commit()?;
    let _ = std::fs::remove_file(&bundle_tmp);
    let remote_head = bundle.head.clone().ok_or_else(|| {
        bad(format!(
            "remote {} returned no head for {}",
            remote_name, branch
        ))
    })?;
    // Fetch the objects but keep the local branch: the merge below decides the
    // new head. Moving it here would discard local changesets.
    let applied = remote::apply_bundle_opts(conn, &bundle, false)?;

    let current = current_branch(conn)?;
    if current == branch && branch_head(conn, &current)?.as_deref() != Some(remote_head.as_str()) {
        merge_fetched(conn, root, remote_name, branch, &remote_head, author)?;
    }
    repo::materialise(conn, root, &current)?;

    // The two derived tables a bundle does not carry, rebuilt the same way the local pull path
    // rebuilds them. Blame ranges are this store's index over the history, and the branch tree is
    // what `status` and `fsck` read; skipping them left an HTTP pull answering "never committed" for
    // every arrived file and reporting the branch tree as stale.
    // Blame is recorded as owed and built when a path is first read.
    if let Err(e) = crate::repo::blame::mark_blame_pending(conn) {
        eprintln!("recording pending blame after this transfer failed: {}", e);
    }
    crate::store::refresh_branch_tree(conn, branch)?;
    // The tracking branch the merge came through, not just the branch that received it. `fsck` reads
    // every branch, and the bundle's changesets land on `<remote>/<branch>` first - so refreshing only
    // `branch` left `stale tree for branch origin/main: 0 row(s) stored, 5 in history` after a pull
    // that had worked. Found by the bench check added with this fix, not by reading the code.
    crate::store::refresh_branch_tree(conn, &format!("{}/{}", remote_name, branch))?;

    ops::record(conn, "pull", Some(&remote_head), Some(remote_name))?;
    println!(
        "pulled {} changeset(s) from {} ({}) into {}",
        applied, remote_name, base, branch
    );
    Ok(())
}

/// Fetch a remote branch without touching the working tree.
///
/// Downloads objects from the remote bundle and records them in the local store,
/// updating remote-tracking refs. Does not check out, merge, or materialise anything.
pub fn cmd_remote_fetch(remote_name: &str, branch: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let (applied, head) = fetch_into(&conn, remote_name, branch)?;
    println!(
        "fetched {} objects from {}/{} (head {})",
        applied,
        remote_name,
        branch,
        &head[..head.len().min(12)]
    );
    Ok(())
}

/// The temp file a bundle is streamed into, named so a branch cannot name a directory.
///
/// The branch was interpolated straight into the file name, so a tracking ref like `origin/main` -
/// which is exactly what `remote replicate` follows - turned `/tmp/gesta-bundle-1234-origin/main`
/// into a path whose parent does not exist. The download then reported
/// `cannot open bundle output: No such file or directory`, which reads like a missing destination
/// directory rather than a branch name with a slash in it.
///
/// Every byte outside `[A-Za-z0-9._-]` becomes `_`, so `origin/main` and `origin_main` would collide;
/// the process id is already in the name and the caller removes it before use, but a caller that
/// fetches two slashed branches in one process would still share a file. The process id plus the
/// sanitized name is kept rather than a hash because the name is what a person sees in `strace` or a
/// leftover file, and a hash would make the leftover unreadable for the sake of a case that does not
/// arise: one command fetches one branch.
fn bundle_temp_name(branch: &str) -> String {
    let safe: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("gesta-bundle-{}-{}", std::process::id(), safe)
}

/// Bring one branch's objects into this store and record the remote-tracking ref.
///
/// Split out of `cmd_remote_fetch` because `replicate` needs the same work without the print, and a
/// replica that re-implemented the fetch would be a second copy of the `have` list, the streaming and
/// the tracking-ref bookkeeping - three places a divergence would be invisible until a replica was
/// quietly behind.
pub(super) fn fetch_into(
    conn: &rusqlite::Connection,
    remote_name: &str,
    branch: &str,
) -> ZResult<(usize, String)> {
    let base = remote_url(conn, remote_name)?;
    let token = remote_token(conn, remote_name)?;
    let have: Vec<String> = ancestors(
        conn,
        &branch_head(conn, branch)?.unwrap_or_else(|| "none".into()),
    )
    .unwrap_or_default();
    let have: Vec<String> = if have == vec!["none".to_string()] {
        Vec::new()
    } else {
        have
    };

    let pin = remote_pin(conn, remote_name)?;
    // Stream the bundle to a temp file instead of buffering it in RAM -
    // removes the 512 MiB MAX_BODY cap on bundle downloads (P4.1).
    let bundle_tmp = std::env::temp_dir().join(bundle_temp_name(branch));
    let _ = std::fs::remove_file(&bundle_tmp);
    http::download_bundle_to_file(
        &http::bundle_stream_url(&base, branch, &have),
        token.as_deref(),
        pin.as_deref(),
        &bundle_tmp,
    )?;
    let tx = conn.unchecked_transaction()?;
    let bundle = remote::Bundle::decode_stream(
        std::fs::File::open(&bundle_tmp)
            .map_err(|e| bad(format!("cannot open bundle temp file: {e}")))?,
        &tx,
    )?;
    tx.commit()?;
    let _ = std::fs::remove_file(&bundle_tmp);
    let remote_head = bundle.head.clone().ok_or_else(|| {
        bad(format!(
            "remote {} returned no head for {}",
            remote_name, branch
        ))
    })?;

    // Fetch the objects but do NOT move the local branch. The remote-tracking ref
    // is updated so `gesta remote merge` can integrate later.
    let applied = remote::apply_bundle_opts(conn, &bundle, false)?;

    // Record the remote-tracking branch
    let tracking = format!("{}/{}", remote_name, branch);
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, ?2, NULL)
         ON CONFLICT(name) DO UPDATE SET head = excluded.head",
        rusqlite::params![tracking, &remote_head],
    )?;
    crate::store::set_branch_head(conn, &tracking, &remote_head)?;

    // Refresh the branch tree for the tracking ref so `fsck` doesn't complain
    crate::store::refresh_branch_tree(conn, &tracking)?;

    ops::record(conn, "fetch", Some(&remote_head), Some(remote_name))?;
    Ok((applied, remote_head))
}

/// Keep this store current from one remote branch, forever.
///
/// A replica is a full store that follows another store's branch: it holds the same objects,
/// answers `/v1/branches` and serves reads. `--bidirectional` makes the pair symmetric: each side
/// fast-forwards when it is behind, pushes when it is ahead, and reports a diverged pair without
/// touching either head. Divergence is resolved by a person, not by last-writer-wins.
///
/// The loop is `fetch_into` - the function behind `gesta remote fetch` - so a replica inherits the
/// resumable download, the `have` list that stops a re-fetch of history it already holds, and the
/// remote-tracking ref bookkeeping. A failure is retried after `retry_secs` and only the last few lines
/// are kept, because a replica runs unattended and an unreachable origin is the normal case for a
/// while, not an emergency.
pub fn cmd_replicate(
    remote_name: &str,
    branch: &str,
    interval_secs: u64,
    retry_secs: u64,
    once: bool,
    serve_as: Option<&str>,
    bidirectional: bool,
) -> ZResult<()> {
    let local_name = serve_as.unwrap_or(branch);
    if bidirectional && local_name != branch {
        return Err(bad(
            "--bidirectional requires --as-branch to name the same branch the remote serves"
                .to_string(),
        ));
    }
    let (root, conn) = open_repo()?;
    let interval = std::time::Duration::from_secs(interval_secs.max(1));
    let retry = std::time::Duration::from_secs(retry_secs.max(1));
    let mut rounds: u64 = 0;
    loop {
        rounds += 1;
        // Read the local head before the fetch, not `last` across rounds. `--once` is a fresh process
        // every time by design (a timer drives it), so a variable carried across rounds could never
        // see a previous value and every round reported "is now" whether or not anything moved. The
        // comparison that survives both shapes is the one against what this store already holds.
        let before = crate::store::branch_head(&conn, local_name)?;
        match fetch_into(&conn, remote_name, branch) {
            Ok((_sent, head)) => {
                // The count `fetch_into` returns is objects *sent*, not objects new: the traversal
                // walks the changeset's whole file list, so a round where nothing moved still reports
                // one. Printing it beside "unchanged" would read as a contradiction, so the number is
                // only shown on the round that actually advanced the head.
                let short = &head[..head.len().min(12)];
                let mut action = None;
                if let Some(local) = serve_as {
                    conn.execute(
                        "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, 0, NULL)
                         ON CONFLICT(name) DO NOTHING",
                        rusqlite::params![local],
                    )?;
                    if bidirectional {
                        // Two writable stores each follow the other. Move this branch only when the
                        // peer is ahead; push when this side is ahead; a diverged pair is reported
                        // and left alone because choosing a winner here would lose a commit.
                        match before.as_deref() {
                            None => {
                                crate::store::set_branch_head(&conn, local, &head)?;
                                crate::store::refresh_branch_tree(&conn, local)?;
                                action = Some(format!(
                                    "{local} is now {short} (from {remote_name}/{branch})"
                                ));
                            }
                            Some(l) if l == head => {}
                            Some(l) => {
                                let remote_anc = ancestors(&conn, &head).unwrap_or_default();
                                if remote_anc.iter().any(|id| id == l) {
                                    crate::store::set_branch_head(&conn, local, &head)?;
                                    crate::store::refresh_branch_tree(&conn, local)?;
                                    action = Some(format!(
                                        "{local} fast-forwarded to {short} (from {remote_name}/{branch})"
                                    ));
                                } else if ancestors(&conn, l)
                                    .unwrap_or_default()
                                    .iter()
                                    .any(|id| id == &head)
                                {
                                    let url = remote_url(&conn, remote_name)?;
                                    match push_http(&conn, &root, remote_name, &url, branch) {
                                        Ok(()) => {
                                            let local_short = &l[..l.len().min(12)];
                                            action = Some(format!(
                                                "pushed {local} {local_short} to {remote_name}/{branch}"
                                            ));
                                        }
                                        Err(e) => {
                                            eprintln!("round {rounds}: {e}");
                                            if once {
                                                return Err(e);
                                            }
                                            std::thread::sleep(retry);
                                            continue;
                                        }
                                    }
                                } else {
                                    let local_short = &l[..l.len().min(12)];
                                    action = Some(format!(
                                        "diverged: {local} {local_short} vs {remote_name}/{branch} {short}; merge one side, nothing overwritten"
                                    ));
                                }
                            }
                        }
                    } else {
                        // The tracking ref is `origin/main`; a client that points at this replica expects
                        // `main`, because that is what the origin serves. Without this the replica answered
                        // `/v1/branches` with `origin/main` and an empty `main`, so a plain
                        // `remote clone <replica>` picked nothing and a `--branch origin/main` was needed -
                        // a replica that is not a drop-in is not a replica.
                        crate::store::set_branch_head(&conn, local, &head)?;
                        crate::store::refresh_branch_tree(&conn, local)?;
                    }
                }
                match action {
                    Some(what) => println!("round {rounds}: {what}"),
                    None if before.as_deref() == Some(head.as_str()) => {
                        println!("round {rounds}: unchanged at {short}")
                    }
                    None => match serve_as {
                        Some(local) => println!(
                            "round {rounds}: {local} is now {short} (from {remote_name}/{branch})"
                        ),
                        None => {
                            println!("round {rounds}: head is now {short} ({remote_name}/{branch})")
                        }
                    },
                }
                if once {
                    return Ok(());
                }
                std::thread::sleep(interval);
            }
            Err(e) => {
                eprintln!("round {rounds}: {e}; retrying in {}s", retry.as_secs());
                if once {
                    return Err(e);
                }
                std::thread::sleep(retry);
            }
        }
    }
}

/// Clone over HTTP: ask for the branch list, fetch the first branch.
pub(super) fn clone_http(
    url: &str,
    target: &Path,
    token: Option<&str>,
    pin: Option<&str>,
    branch: Option<&str>,
    depth: Option<usize>,
    sparse: &[String],
) -> ZResult<()> {
    let base = url.trim_end_matches('/');

    let (status, body) =
        http::request_with_pin("GET", &format!("{}/v1/branches", base), None, token, pin)?;
    if status != 200 {
        return Err(bad(format!(
            "cannot list branches at {} ({}): {}",
            base,
            status,
            String::from_utf8_lossy(&body).trim()
        )));
    }
    let listing = String::from_utf8_lossy(&body).to_string();
    // `--branch` names what to check out; without one, `main` when the server lists it.
    let branch = match branch {
        Some(want) => {
            let known = listing
                .lines()
                .any(|l| l.split('\t').next().map(|n| n == want).unwrap_or(false));
            if !known {
                return Err(bad(format!(
                    "{} has no branch {}; it serves: {}",
                    base,
                    want,
                    listing
                        .lines()
                        .filter_map(|l| l.split('\t').next())
                        .filter(|n| !n.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
            want.to_string()
        }
        None => pick_main_from_listing(&listing)?,
    };

    // Stream the bundle to a temp file instead of buffering it in RAM -
    // removes the 512 MiB MAX_BODY cap on bundle downloads (P4.1).
    let bundle_tmp = std::env::temp_dir().join(bundle_temp_name(&branch));
    let _ = std::fs::remove_file(&bundle_tmp);
    http::download_bundle_to_file(
        &http::bundle_stream_url_sparse(base, &branch, &[], depth, sparse),
        token,
        pin,
        &bundle_tmp,
    )?;
    // A branch with no changeset is served as a 200 with an empty body, so a decode of it reports
    // `incomplete deflate stream`. That is the wrong sentence for a question about which branch was
    // named, and it was the visible half of a clone picking an empty `main` over the only branch that
    // had anything in it. Named here so the message says what happened.
    if std::fs::metadata(&bundle_tmp).map(|m| m.len()).unwrap_or(0) == 0 {
        let _ = std::fs::remove_file(&bundle_tmp);
        return Err(bad(format!(
            "branch `{branch}` has no changeset on the remote, so there is nothing to clone; \
             `gesta remote branches <url>` lists what is there"
        )));
    }
    let zf = repo_dir(target);
    fs::create_dir_all(&zf)?;
    let conn = open_db(target)?;
    init_schema(&conn)?;
    let tx = conn.unchecked_transaction()?;
    let bundle = remote::Bundle::decode_stream(
        std::fs::File::open(&bundle_tmp)
            .map_err(|e| bad(format!("cannot open bundle temp file: {e}")))?,
        &tx,
    )?;
    tx.commit()?;
    let _ = std::fs::remove_file(&bundle_tmp);
    remote::apply_bundle(&conn, &bundle)?;
    set_state(&conn, "current_branch", &branch)?;
    if !sparse.is_empty() {
        crate::store::sparse::SparseScope {
            patterns: sparse.to_vec(),
        }
        .save(&conn)?;
    }
    // `clone --token` is the second door into the same defect (#201): it wrote the credential to
    // `remotes.token`, so a clone made with a token carried it in clear and the bench went red on
    // three steps at once - the push that followed found no token, because nothing reads the column
    // any more. Same rule here as in `remote add`: the store, or the environment, or nothing.
    if let Some(t) = token {
        match crate::support::secrets::SecretStore::from_env() {
            Ok(store) => {
                store.put(&crate::support::secrets::remote_entry_name("origin"), t)?;
            }
            Err(_) => {
                // Not fatal: the clone already succeeded and the history is on disk. The token is
                // simply not kept, which means the next push needs the variable - so say the name.
                eprintln!(
                    "gesta: cloned, but the token was not kept: no passphrase for the secret \
                     store. Set {} before pushing.",
                    crate::support::secrets::env_name_for_remote("origin")
                );
            }
        }
    }
    conn.execute(
        "INSERT INTO remotes(name, url, token) VALUES('origin', ?1, NULL)
         ON CONFLICT(name) DO UPDATE SET url = excluded.url, token = NULL",
        rusqlite::params![url],
    )?;
    // A shallow clone restores from the snapshot the bundle carried (#285).
    //
    // Cutting the chain removed the changesets that created the older files, and `restore_worktree`
    // rebuilds the tree by replaying what survives, so those files were simply absent from disk while
    // the clone printed success. The other two clone paths already answered this way; this one - the
    // path `remote clone` actually takes over HTTP - did not.
    let written = if bundle.snapshot.is_empty() {
        repo::restore_worktree(&conn, target, &branch)?.0
    } else {
        restore_from_snapshot(&conn, target, &bundle.snapshot)?
    };

    // See the bundle path in `cmd_clone`: a bundle carries history, not this store's index over it,
    // so blame has to be derived on arrival. This is the function `remote clone` actually reaches
    // over HTTP, and it was the third of three clone paths, which is why fixing the first two left
    // the bench still reading zeros.
    // Blame is recorded as owed and built when a path is first read.
    if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
        eprintln!("recording pending blame after this transfer failed: {}", e);
    }

    println!(
        "cloned {} into {} (branch {}, {} changeset(s), {} file(s){})",
        base,
        target.display(),
        branch,
        bundle.changesets.len(),
        written,
        match depth {
            Some(d) => format!(", shallow depth {}", d),
            None => String::new(),
        }
    );
    Ok(())
}

/// Serve this repository over HTTP.
///
/// Tokens come from `.gesta/auth`, one `token:role:name` per line. Without
/// that file the server only binds to loopback, so an open port with no
/// password is never the accidental default.
/// Watch the working tree and record changed paths for `status`.
pub fn cmd_watch() -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let rules = crate::repo::load_ignore_rules(&root, &conn)?;
    let attrs = crate::support::attributes::Rules::load(&root);
    // The watches go on first, then the baseline scan writes the cache. A change between the two is
    // queued by the kernel and applied after `ready`, so there is no window in which it is lost.
    let mut watcher = crate::store::watch::Watcher::start(&root)?;
    let _ = crate::store::cache::scan_with_cache_opts(&conn, &root, &rules, &attrs, false)?;
    while watcher.pump(0).unwrap_or(0) > 0 {}
    watcher.ready()?;
    println!("watching {} (Ctrl-C to stop)", root.display());
    loop {
        if watcher.pump(-1).is_err() {
            break;
        }
    }
    Ok(())
}

fn forward_for(root: &Path) -> Option<crate::support::audit_forward::Forwarder> {
    // The audit collector is configured by two entries in `.gesta/audit-url` and
    // `.gesta/audit-token`, so a collector that moves is a file edit rather than a flag on every
    // command. The token lives in its own file so the URL, which proxies log, never carries it.
    let url_path = crate::repo_dir(root).join("audit-url");
    match std::fs::read_to_string(&url_path) {
        Ok(url) if !url.trim().is_empty() => {
            let token = std::fs::read_to_string(crate::repo_dir(root).join("audit-token"))
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            Some(crate::support::audit_forward::Forwarder::start(
                url.trim().to_string(),
                token,
            ))
        }
        _ => None,
    }
}

fn mounted_repos(dir: &Path) -> ZResult<Vec<crate::transport::http::MountedRepo>> {
    let mut repos = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| bad(format!("cannot read --repos {}: {}", dir.display(), e)))?;
    for entry in entries {
        let entry = entry.map_err(|e| bad(format!("cannot read --repos entry: {}", e)))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if !crate::repo_dir(&path).join("gesta.db").is_file() {
            if crate::repo_dir(&path).exists() {
                return Err(bad(format!(
                    "{} has a repo directory but no gesta.db",
                    path.display()
                )));
            }
            continue;
        }
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(bad(format!(
                "repository name {:?} must use ASCII letters, digits, '.', '_' or '-'",
                name
            )));
        }
        let auth = auth::Auth::from_entries(&read_auth_file(&path)?);
        let forward = forward_for(&path);
        repos.push(crate::transport::http::MountedRepo {
            name,
            root: path,
            auth,
            forward,
        });
    }
    repos.sort_by(|a, b| a.name.cmp(&b.name));
    if repos.is_empty() {
        return Err(bad(format!(
            "--repos {} contains no repositories",
            dir.display()
        )));
    }
    Ok(repos)
}

pub fn cmd_serve(
    bind: &str,
    port: u16,
    stdio: bool,
    read_only: bool,
    tls: Option<&str>,
    #[allow(unused_variables)] key: Option<&str>,
    repos: Option<&str>,
) -> ZResult<()> {
    crate::transport::http::set_read_only(read_only);
    if let Some(dir) = repos {
        if stdio {
            return Err(bad("--repos cannot be combined with --stdio"));
        }
        if tls.is_some() {
            return Err(bad(
                "--repos serves plain HTTP; --tls is not supported with it",
            ));
        }
        let mounts = mounted_repos(Path::new(dir))?;
        return http::serve_repos(bind.to_string(), port, mounts);
    }
    // Open once to validate the store, then let go: a Connection kept for the life of the server
    // keeps the WAL-index mapping of a -shm that another writer checkpointed and unlinked, and
    // every request that opens its own connection then fails with SQLITE_IOERR_SHORT_READ.
    let (root, conn) = open_repo()?;
    drop(conn);

    // An sshd forced command runs one process for one connection. The protocol is on stdin and
    // stdout; binding a port here would open a second server the operator did not ask for.
    if stdio {
        return crate::transport::stdio::serve_stdio(&root);
    }
    let auth = auth::Auth::from_entries(&read_auth_file(&root)?);
    let forward = forward_for(&root);

    // Without the tls feature the flags still parse, so the error names the
    // cause. A build that silently ignores --tls would be the worst outcome: the
    // operator would believe the port is encrypted.
    #[cfg(not(feature = "tls"))]
    if tls.is_some() {
        return Err(bad(
            "this build has no TLS support: rebuild with --features tls",
        ));
    }

    match tls {
        None => http::serve(root, bind.to_string(), port, auth, forward),
        #[cfg(feature = "tls")]
        Some("self-signed") => {
            let forward = forward.clone();
            let _ = &forward;
            // A generated certificate is for a private network. Writing it under
            // The repository directory keeps it with the code and out of a changeset,
            // since that directory is never tracked.
            let dir = repo_dir(&root);
            let (cert, key_path, fp) = crate::transport::tls::generate_self_signed(bind, &dir)?;
            println!("generated {} and {}", cert.display(), key_path.display());
            println!("pin this on clients with --pin {}", fp);
            http::serve_tls(root, bind.to_string(), port, auth, &cert, &key_path)
        }
        #[cfg(feature = "tls")]
        Some(cert_path) => {
            let key_path = key
                .map(std::path::PathBuf::from)
                .ok_or_else(|| bad("--tls <cert> needs --key <key.pem>"))?;
            http::serve_tls(
                root,
                bind.to_string(),
                port,
                auth,
                &std::path::PathBuf::from(cert_path),
                &key_path,
            )
        }
        // The early return above covers every Some(_) in a build without the
        // feature. Restating it as an error keeps the invariant visible: if that
        // early return is ever moved, this is a message instead of a crash.
        #[cfg(not(feature = "tls"))]
        Some(_) => Err(bad(
            "this build has no TLS support: rebuild with --features tls",
        )),
    }
}

// Remote credentials live in `cli/tokens.rs` (#379); `main.rs` reaches them through `cli`.
use crate::cli::tokens::read_auth_file;
pub use crate::cli::tokens::*;

/// List what a remote holds.
///
/// An object store is asked through its own listing, and an HTTP remote through `/v1/branches`, which
/// the server has answered since bundles were split from the ref fetch. The old comment here said an
/// HTTP listing would need an endpoint no deployment is required to expose; that endpoint exists, and
/// the clone error path already tells a person to use this command, so leaving it unimplemented made
/// a message point at a command that could not answer.
///
/// An HTTP listing prints the head as well as the name. That second column is the thing that decides
/// a clone: `main` with no head is a branch that cannot be cloned, and a listing without heads cannot
/// show the difference.
pub fn cmd_remote_ls(remote_name: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let url = remote_url(&conn, remote_name)?;

    if url.starts_with("http://") || url.starts_with("https://") {
        let base = url.trim_end_matches('/');
        let token = remote_token(&conn, remote_name)?;
        let pin = crate::store::get_state(&conn, "pin")?;
        let (status, body) = http::request_with_pin(
            "GET",
            &format!("{base}/v1/branches"),
            None,
            token.as_deref(),
            pin.as_deref(),
        )?;
        if status != 200 {
            return Err(bad(format!(
                "cannot list branches at {base} ({status}): {}",
                String::from_utf8_lossy(&body).trim()
            )));
        }
        let listing = String::from_utf8_lossy(&body);
        let rows: Vec<(&str, &str)> = listing
            .lines()
            .filter_map(|l| {
                let mut p = l.split('\t');
                let name = p.next().filter(|s| !s.is_empty())?;
                Some((name, p.next().unwrap_or("-").trim()))
            })
            .collect();
        if rows.is_empty() {
            println!("no branches at {base}");
            return Ok(());
        }
        println!("{base} ({} branch(es))", rows.len());
        for (name, head) in rows {
            if head == "-" || head.is_empty() {
                println!("  {name}  (no changeset, cannot be cloned)");
            } else {
                println!("  {name}  {head}");
            }
        }
        return Ok(());
    }

    if url.starts_with("s3://") {
        let (cfg, prefix) = crate::transport::s3::S3Config::from_url(&url)?;
        let branches = cfg.list_branches(&prefix)?;
        if branches.is_empty() {
            println!("no branches at s3://{}/{}", cfg.bucket, prefix);
        } else {
            println!(
                "s3://{}/{} ({} branch(es))",
                cfg.bucket,
                prefix,
                branches.len()
            );
            for b in branches {
                println!("  {}", b);
            }
        }
        return Ok(());
    }

    Err(bad(format!(
        "cannot list {url}: it is a filesystem path, which already answers through its own database \
         (`gesta -C <path> branch list`), and this command speaks s3:// and http(s)://"
    )))
}

/// Write the files named by a snapshot to disk.
///
/// Used for a shallow clone, where the changeset chain no longer describes the tree.
/// Every path is written, and a path already on disk that the snapshot does not name is
/// left alone rather than deleted: this runs into an empty directory in the normal case,
/// so a deletion here would only ever be wrong.
pub(super) fn restore_from_snapshot(
    conn: &Connection,
    root: &Path,
    snapshot: &[(String, String)],
) -> ZResult<usize> {
    let mut written = 0usize;
    for (path, hash) in snapshot {
        // A path from a bundle is not trusted. The `..` check that stood here missed the other way
        // out: `Path::join` with an absolute value discards the root, so `/etc/cron.d/x` passed and
        // was written outside the repository with attacker-chosen content. One rule, the same one the
        // tree checkout and the empty-content entry use.
        if !crate::support::paths::is_repo_relative(path) {
            return Err(bad(format!(
                "unsafe path in a bundle snapshot: {} (absolute, or climbing out)",
                path
            )));
        }
        // Bytes, so a binary file arrives whole. Asking for text refused the clone with a
        // message about UTF-8 from a repository that only held a PNG.
        let content = crate::store::get_object_bytes(conn, hash)?;
        let target = root.join(path);
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&target, &content)?;
        written += 1;
    }
    Ok(written)
}

/// `remote deepen`: take more of the history from a remote.
///
/// A shallow clone is otherwise a one way door. Everything it kept works, and asking
/// about anything older has no answer, which turns "I cloned quickly" into "I cannot
/// read history" with no way back short of cloning again.
///
/// Deepening does not move the branch head and does not touch the working tree: it adds
/// changesets that sit below the boundary. That matters because it means the command is
/// safe to run in a repository with uncommitted work.
pub fn cmd_deepen(
    depth: Option<usize>,
    unshallow: bool,
    remote_name: &str,
    branch: &str,
    dry_run: bool,
) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let url = remote_url(&conn, remote_name)?;

    if !url.starts_with("s3://") {
        return Err(bad(
            "deepening is only supported for s3:// remotes, because it needs the whole history in one object"
                .to_string(),
        ));
    }
    if depth.is_none() && !unshallow {
        return Err(bad(
            "say how much history to take: --depth <n> or --unshallow".to_string(),
        ));
    }

    let boundaries: Vec<String> = {
        let mut stmt = conn.prepare("SELECT changeset_id FROM shallow_roots WHERE branch = ?1")?;
        let rows = stmt.query_map(rusqlite::params![branch], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if boundaries.is_empty() {
        println!("{} is not shallow, nothing to deepen", branch);
        return Ok(());
    }

    let local_count = crate::store::ancestors_bfs(
        &conn,
        &branch_head(&conn, branch)?.ok_or_else(|| bad(format!("{} has no head", branch)))?,
    )?
    .len();

    let extra = if unshallow {
        None
    } else {
        Some(depth.unwrap_or(0))
    };
    let target = match extra {
        None => usize::MAX,
        Some(d) => local_count + d,
    };

    if dry_run {
        // The number the caller wants is how many MORE changesets arrive, not the size the clone
        // will end up at. `target` is local_count + depth, so printing it told a repository holding
        // 50 that deepening by 10 would take "up to 60 more".
        println!(
            "would take up to {} changeset(s) more for {} ({} held now)",
            if target == usize::MAX {
                "all".to_string()
            } else {
                (target - local_count).to_string()
            },
            branch,
            local_count
        );
        return Ok(());
    }

    let (cfg, prefix) = crate::transport::s3::S3Config::from_url(&url)?;
    let key = crate::transport::s3::key_for(&prefix, branch);
    let bytes = cfg
        .get(&key)?
        .ok_or_else(|| crate::bad(format!("the bucket has no object at {}", key)))?;
    let mut bundle = remote::Bundle::decode(&bytes)?;

    let available = bundle.changesets.len();
    if available < local_count {
        return Err(bad(format!(
            "the remote holds {} changeset(s) but this clone has {}, so deepening would lose history",
            available, local_count
        )));
    }

    if target >= available {
        println!(
            "the remote holds {} changeset(s), which is all of it; removing the boundary",
            available
        );
    } else {
        println!(
            "taking {} of {} changeset(s) from the remote",
            target, available
        );
        // Keep the newest `target`, then apply the rest on top of what is here.
        let keep_from = available - target;
        let wanted: std::collections::HashSet<String> = bundle.changesets[keep_from..]
            .iter()
            .map(|c| c.id.clone())
            .collect();
        let cut_bundle = {
            let mut b = bundle.clone();
            b.changesets = b.changesets.split_off(keep_from);
            b.versions.retain(|(_, _, _, cs, _)| wanted.contains(cs));
            b.files.retain(|(cs, _, _, _)| wanted.contains(cs));
            b.snapshot = Vec::new();
            b.shallow_root = None;
            b
        };
        // Objects and deltas are cheap to carry and hard to filter safely, so the
        // receiving side keeps them; a duplicate object is ignored on insert.
        let mut b = cut_bundle;
        b.objects = bundle.objects.clone();
        b.deltas = bundle.deltas.clone();
        b.hashes = bundle.hashes.clone();
        bundle = b;
    }

    // `apply_bundle_opts` with move_branch false adds rows without moving the head.
    let before_head = branch_head(&conn, branch)?.ok_or_else(|| bad("no head".to_string()))?;
    let before = crate::store::ancestors_bfs(&conn, &before_head)?.len();
    remote::apply_bundle_opts(&conn, &bundle, false)?;

    // Recompute the boundary from what is actually held now. The first version deleted
    // the old row and only re-added it when a parent was missing, which left no row at
    // all when the chain was still cut and made a later `--unshallow` report that there
    // was nothing to deepen.
    conn.execute(
        "DELETE FROM shallow_roots WHERE branch = ?1",
        rusqlite::params![branch],
    )?;
    let head = branch_head(&conn, branch)?.ok_or_else(|| bad("no head".to_string()))?;
    let chain = crate::store::ancestors_bfs(&conn, &head)?;
    // Every changeset whose parent is not held is a boundary. Taking the last element of
    // the chain was wrong: a breadth-first walk is ordered by distance from the head, not
    // by age, so the last element is not necessarily the oldest and the boundary row was
    // silently dropped, which made a later `--unshallow` claim there was nothing to do.
    let mut still_shallow = false;
    for id in &chain {
        let (p1, _) = crate::store::parents_of_public(&conn, id)?;
        if let Some(parent) = p1 {
            let present: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM changesets WHERE id = ?1",
                    rusqlite::params![parent],
                    |r| r.get(0),
                )
                .optional()?;
            if present.is_none() {
                still_shallow = true;
                conn.execute(
                    "INSERT OR IGNORE INTO shallow_roots(changeset_id, branch, created_at)
                     VALUES(?1, ?2, ?3)",
                    rusqlite::params![id, branch, now()],
                )?;
            }
        }
    }

    // Deepening adds changesets, so the committed tree has to be rebuilt from the new
    // history. Skipping this left the tree describing only the changesets the clone
    // arrived with, and `fsck` reported it as stale with five paths missing.
    crate::store::refresh_branch_tree(&conn, branch)?;

    // The added figure counts this branch's own ancestors before and after, not the store's total.
    // `COUNT(*) FROM changesets` counts every branch, so a repository with 200 changesets across
    // branches deepening one branch by 10 reported 160 added.
    let head_after = branch_head(&conn, branch)?.ok_or_else(|| bad("no head".to_string()))?;
    let after = crate::store::ancestors_bfs(&conn, &head_after)?.len();
    let _ = root;
    println!(
        "{} now holds {} changeset(s), {} added{}",
        branch,
        after,
        after.saturating_sub(before),
        if still_shallow {
            ", still shallow"
        } else {
            ", no boundary left"
        }
    );
    Ok(())
}

/// Say which attribute rule decides what happens to a path, and what the two answers are.
///
/// Same reasoning as `ignore why`: a rule file where the last matching rule wins is easy to write
/// and hard to read back, and a person who wonders why a file keeps appearing as a whole-file diff
/// should not have to replay the matching by hand.
pub fn cmd_attributes_why(path: &str, json: bool) -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let rules = crate::support::attributes::Rules::load(&root);
    let decision = crate::support::attributes::explain(&rules, path);
    let plan = crate::support::attributes::plan_for(&rules, path);

    if json {
        crate::cli::emit_object(vec![
            ("path", crate::support::json::Json::str(path.to_string())),
            (
                "text",
                crate::support::json::Json::str(decision["text"].clone()),
            ),
            (
                "eol",
                crate::support::json::Json::str(decision["eol"].clone()),
            ),
            (
                "rule",
                crate::support::json::Json::str(decision["rule"].clone()),
            ),
            (
                "stored_as_lf",
                crate::support::json::Json::Bool(plan.normalise),
            ),
            (
                "rules",
                crate::support::json::Json::int(rules.rules.len() as i64),
            ),
            (
                "source",
                match &rules.source {
                    Some(s) => crate::support::json::Json::str(s.clone()),
                    None => crate::support::json::Json::Null,
                },
            ),
            (
                "unimplemented",
                crate::support::json::Json::arr(
                    rules
                        .unknown
                        .iter()
                        .map(|u| crate::support::json::Json::str(u.clone()))
                        .collect(),
                ),
            ),
        ]);
        return Ok(());
    }

    println!("{}", path);
    if rules.is_empty() {
        println!("  no attribute rules, so the default applies");
    } else {
        println!(
            "  decided by: {} (last matching rule wins)",
            decision["rule"]
        );
    }
    println!("  text: {}   eol: {}", decision["text"], decision["eol"]);
    println!(
        "  stored as: {}",
        if plan.normalise {
            "LF line endings"
        } else {
            "byte for byte"
        }
    );
    if let Some(eol) = plan.checkout {
        println!(
            "  written to the working tree with: {}",
            match eol {
                crate::support::attributes::Eol::Lf => "LF",
                crate::support::attributes::Eol::Crlf => "CRLF",
            }
        );
    } else {
        println!("  written to the working tree as stored");
    }
    if let Some(src) = &rules.source {
        println!("  {} rule(s) from {}", rules.rules.len(), src);
    }
    // A rule that did nothing used to be indistinguishable from one that worked (#92): the token fell
    // through `_ => continue` and the file kept whatever the broad rule gave it. Naming the tokens is
    // the whole difference between "your `!eol` is honoured" and "your `!eol` was ignored".
    if !rules.unknown.is_empty() {
        println!(
            "  {} attribute(s) this build does not implement, so they did nothing:",
            rules.unknown.len()
        );
        for u in &rules.unknown {
            match u.split_once('\t') {
                Some((pattern, token)) => println!("    {} {}", pattern, token),
                None => println!("    {}", u),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
