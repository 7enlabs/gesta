//! The repository itself: init, mount, mcp, and the guards a commit runs through.

use super::*;

use rustc_hash::FxHashMap;

/// Whether this database already holds the schema, asking the database rather than guessing.
///
/// `COUNT(*)` always returns a row, so a failure here means the database could not answer - a lock,
/// a corrupt file. That distinction is the whole point: answering "could not read" with 0 sends the
/// caller to `init_schema`, which writes a fresh schema over a store it never read. Reporting the
/// error leaves the damaged store alone, which is the only recoverable outcome.
///
/// Split out of `cmd_init` so the distinction can be tested without a terminal or a directory.
fn schema_present(conn: &Connection) -> ZResult<bool> {
    let has_schema: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='changesets'",
        [],
        |r| r.get(0),
    )?;
    Ok(has_schema > 0)
}

/// Create the store in `root` with an empty `main` branch, and answer its `.gesta` path.
///
/// Shared with `attach`, which builds the same store beside a git repository it did not create.
/// Keeping the two on one function is what stops `attach` from growing a store shape that `init`
/// would never write.
pub fn create_store(root: &std::path::Path, bare: bool) -> ZResult<std::path::PathBuf> {
    let zf = repo_dir(root);
    fs::create_dir_all(&zf)?;
    let conn = open_db(root)?;
    init_schema(&conn)?;
    conn.execute(
        "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
        rusqlite::params![now()],
    )?;
    set_state(&conn, "current_branch", "main")?;
    set_state(&conn, "created_at", &now().to_string())?;
    if bare {
        // A bare repository keeps the database in the current directory and no
        // working tree: the scanner refuses to track anything.
        set_state(&conn, "bare", "1")?;
    }
    Ok(zf)
}

pub fn cmd_init(bare: bool) -> ZResult<()> {
    let root = std::env::current_dir()?;
    let zf = repo_dir(&root);
    if zf.is_dir() {
        // The directory can exist with no database inside it: a restore that failed part way, a
        // half copied project, a `.gesta` left behind after its file was deleted. Reporting "already
        // a repository" then leaves every command failing with "no such table: changesets" and no
        // way to recover except deleting the directory by hand.
        let conn = open_db(&root)?;
        if schema_present(&conn)? {
            println!("already a repository: {}", zf.display());
            return Ok(());
        }
        init_schema(&conn)?;
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![now()],
        )?;
        set_state(&conn, "current_branch", "main")?;
        set_state(&conn, "created_at", &now().to_string())?;
        println!("repaired an empty repository: {}", zf.display());
        return Ok(());
    }
    let zf = create_store(&root, bare)?;
    println!("initialized repository at {}", zf.display());
    println!("branch: main (no changesets yet)");
    Ok(())
}

/// Run the MCP server. stdout belongs to the protocol, so nothing else may
/// write to it while this runs.
pub fn cmd_mcp() -> ZResult<()> {
    let root = repo_root()?;
    mcp::serve_stdio(&root)
}

/// Call one MCP tool without a client. This is the portable form of mcpfs's generated scripts:
/// one binary, the same dispatch as stdio, no daemon and no platform-specific wrapper.
pub fn cmd_mcp_call(
    tool: Option<&str>,
    input: Option<&str>,
    list: bool,
    json_out: bool,
) -> ZResult<()> {
    if list {
        let defs = mcp::tool_definitions();
        if let crate::support::json::Json::Arr(items) = defs {
            for item in items {
                let name = crate::support::json::field(&item, "name")
                    .and_then(crate::support::json::as_str)
                    .unwrap_or("?");
                let description = crate::support::json::field(&item, "description")
                    .and_then(crate::support::json::as_str)
                    .unwrap_or("");
                println!("{}\t{}", name, description);
            }
        }
        return Ok(());
    }
    let Some(tool) = tool else {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Usage,
            "mcp call needs a tool name, for example `gesta mcp call gesta_status`".to_string(),
        )));
    };
    let args = match input {
        Some(text) => crate::support::json::parse(text)
            .map_err(|e| crate::bad(format!("tool arguments are not JSON: {}", e)))?,
        None => crate::support::json::Json::obj(vec![]),
    };
    let root = repo_root()?;
    let value = mcp::call_for_cli(&root, tool, &args)?;
    // The global JSON path owns the only door to stdout. `--json` is accepted so a caller can be
    // explicit, but the bridge already returns a document and must not print a second one.
    let _ = json_out;
    crate::cli::jsonutil::emit(value);
    Ok(())
}

/// Find a tool by a literal match on its name or description, the same rule as mcpfs `search`.
pub fn cmd_mcp_search(term: &str) -> ZResult<()> {
    let needle = term.to_lowercase();
    if let crate::support::json::Json::Arr(items) = mcp::tool_definitions() {
        for item in items {
            let name = crate::support::json::field(&item, "name")
                .and_then(crate::support::json::as_str)
                .unwrap_or("?");
            let description = crate::support::json::field(&item, "description")
                .and_then(crate::support::json::as_str)
                .unwrap_or("");
            if name.to_lowercase().contains(&needle) || description.to_lowercase().contains(&needle)
            {
                println!("{}\t{}", name, description);
            }
        }
    }
    Ok(())
}

/// Present a branch as a filesystem without checking it out.
///
/// The branch is resolved once, before the mount: a caller that leaves it out gets whatever branch is
/// current at mount time, and the mount keeps showing that branch even if the repository moves to
/// another one, because a view that changed its contents under a reader mid-read would be worse than
/// a stale view.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn cmd_mount(
    target: Option<String>,
    branch: Option<&str>,
    via: Option<&str>,
    remote: Option<&str>,
    token: Option<&str>,
) -> ZResult<()> {
    // clap's message for a missing argument says only that a token is absent. A refusal that names
    // the shape is what a caller can act on, and a mount is the command where the shape is least
    // obvious: the target is a directory on Linux and a drive letter or directory on Windows.
    let Some(target) = target else {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Usage,
            format!(
                "mount needs somewhere to mount, for example `gesta mount {}`",
                if cfg!(windows) { "X:" } else { "/mnt/gesta" }
            ),
        )));
    };
    let target = &target;
    if let Some(remote) = remote {
        if via.is_some() && via != Some("nfs") {
            return Err(Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Usage,
                "a remote mount reads objects lazily and cannot use `--via fuse`".to_string(),
            )));
        }
        #[cfg(unix)]
        {
            let cache_root =
                crate::repo_root().unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
            let rev = branch.unwrap_or("HEAD");
            return crate::store::nfs::mount_remote(remote, rev, token, &cache_root, target);
        }
        #[cfg(not(unix))]
        {
            return Err(Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Usage,
                "a remote mount is only available on unix".to_string(),
            )));
        }
    }
    let (root, conn) = open_repo()?;
    let branch = match branch {
        Some(b) => b.to_string(),
        None => current_branch(&conn)?,
    };
    drop(conn);
    // `--via nfs` runs the NFS server on any unix. It is the only driver a macOS runner can exercise,
    // and Linux speaks NFSv3 as a client too, so the same code path is tested on a free machine.
    match via {
        Some("nfs") => {
            #[cfg(unix)]
            return crate::store::nfs::mount(&root, &branch, target);
            #[cfg(not(unix))]
            return Err(Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Usage,
                "the nfs driver is unix only; on Windows use the default fuse driver".to_string(),
            )));
        }
        // On macOS the FUSE driver does not exist without macFUSE, so asking for it by name must
        // say that rather than quietly mounting something else.
        Some("fuse") => {
            #[cfg(target_os = "macos")]
            return Err(Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Usage,
                "there is no fuse driver on macOS without macFUSE; use `--via nfs`, which is the \
                 default here"
                    .to_string(),
            )));
        }
        None => {}
        Some(other) => {
            return Err(Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Usage,
                format!(
                    "unknown mount driver {:?}: the drivers are `fuse` and `nfs`",
                    other
                ),
            )));
        }
    }
    #[cfg(windows)]
    return crate::store::vfs::mount(&root, &branch, target);
    #[cfg(target_os = "linux")]
    return crate::store::fuse_mount::mount(&root, &branch, target);
    // macOS has no FUSE without a kernel extension and a human to approve it, so the branch is served
    // as NFSv3 on the loopback and the kernel mounts that. Same lookups, different wire.
    #[cfg(target_os = "macos")]
    return crate::store::nfs::mount(&root, &branch, target);
}

/// Scan the content a changeset is about to store, and refuse if it looks like a credential.
///
/// At commit time, on the bytes that are about to become the record, because that is the last moment
/// where refusing costs nothing. After the commit the secret is in the history, and removing it means
/// rewriting a record other people may already have.
///
/// A finding is refused rather than warned about by default. A warning in a stream of output is a
/// warning nobody reads, and the alternative to a refused commit is a command that names the exact
/// entry to add to the allowlist, which takes one line.
#[cfg(not(feature = "regex"))]
pub(crate) fn refuse_secrets(_conn: &Connection, _root: &Path, _id: &str) -> ZResult<()> {
    // A build without the scanner cannot check, and returning `Ok(())` made that a gate that fails
    // open (#324). Every commit path always calls this function, so the missing feature silently
    // turned the commit-time secret check into a no-op while `secret scan` next door answers with a
    // clear Usage error for the same missing feature. Refusing is the only honest answer: a commit
    // this binary cannot check must not look checked.
    Err(Box::new(crate::support::error::Error::new(
        crate::support::error::Code::Usage,
        "this build has no secret scanner, so it cannot check a commit for secrets; \
         rebuild with the `regex` feature, or commit with a build that has it"
            .to_string(),
    )))
}

#[cfg(feature = "regex")]
pub(crate) fn refuse_secrets(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    id: &str,
) -> ZResult<()> {
    let paths: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT path FROM changeset_files WHERE changeset_id = ?1 AND new_hash IS NOT NULL",
        )?;
        let rows = stmt.query_map(rusqlite::params![id], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if paths.is_empty() {
        return Ok(());
    }

    let mut scanner = crate::support::leak::Scanner::default();
    scanner.load_allowlist(root);

    let mut found: Vec<crate::support::leak::Finding> = Vec::new();
    for path in &paths {
        if !crate::support::leak::worth_scanning(path) {
            continue;
        }
        // The bytes the commit would store, not the file on disk: the working tree may have moved
        // on, and the question is what becomes the record.
        let hash: String = match conn.query_row(
            "SELECT new_hash FROM changeset_files WHERE changeset_id = ?1 AND path = ?2",
            rusqlite::params![id, path],
            |r| r.get::<_, Option<String>>(0),
        ) {
            Ok(Some(h)) => h,
            _ => continue,
        };
        let body = match crate::store::get_object(conn, &hash) {
            Ok(b) => b,
            // A binary object is not text and is not scanned; `worth_scanning` covers most of it,
            // and this covers the rest without turning a commit into an error about encoding.
            Err(_) => continue,
        };
        found.extend(scanner.scan_text(path, &body));
    }

    if found.is_empty() {
        return Ok(());
    }

    let mut msg = format!(
        "{} possible secret(s) in this changeset. Nothing was written.\n",
        found.len()
    );
    for f in found.iter().take(10) {
        msg.push_str(&format!("  {}  {}  {}\n", f.path, f.rule, f.redacted));
    }
    if found.len() > 10 {
        // A capped list says where the rest is. A count alone leaves the reader knowing something
        // exists and unable to see it, which matters more here than anywhere: this is the message
        // that stops a commit, so the operator needs the whole list to decide.
        msg.push_str(&format!(
            "  ... and {} more (gesta secret scan lists every one)\n",
            found.len() - 10
        ));
    }
    msg.push_str(
        "\nIf one of these is a fixture rather than a credential, add it to .gesta/secret-allowlist:\n",
    );
    for f in found.iter().take(3) {
        msg.push_str(&format!("  path {}\n", f.path));
    }
    msg.push_str(
        "  rule <id>        turn a rule off for this repository\n  stopword <word>  treat a match as a placeholder\n",
    );
    Err(bad(msg))
}

/// Pending changesets whose recorded content no longer matches the working tree.
///
/// This is what a lost update looks like from the outside: two writers snapshot the same
/// base, one commits, and the other's snapshot now describes a file that has moved on. The
/// commit itself is not wrong at the database level, which is why nothing complained.
pub(crate) fn pending_out_of_date(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    _total: i64,
) -> ZResult<Vec<(String, Vec<String>)>> {
    let pending: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT cf.changeset_id, cf.path
             FROM changesets c JOIN changeset_files cf ON cf.changeset_id = c.id
             WHERE c.status = 'pending' ORDER BY cf.changeset_id, cf.path",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    // The hash of a file whose stat has not moved is already in the cache. Asking it for each path
    // turns the staleness check from "read 1.6 GB per pending changeset" into "stat each file once",
    // which is what this function should always have cost: it runs on every `status`.
    let known: FxHashMap<String, (i64, i64, String)> = crate::store::cache::load_cache(conn)?;
    let attrs = crate::support::attributes::Rules::load(root);
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);

    let mut stale: Vec<(String, Vec<String>)> = Vec::new();
    for (id, path) in pending {
        let recorded: Option<String> = conn
            .query_row(
                "SELECT new_hash FROM changeset_files WHERE changeset_id = ?1 AND path = ?2",
                rusqlite::params![id, path],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let on_disk = disk_hash(root, &known, &attrs, &path, now_ns);
        let moved = match (recorded.as_deref(), on_disk.as_deref()) {
            (Some(wanted), Some(on_disk)) => wanted != on_disk,
            // A path added by an API write has no disk file and a path the changeset deletes has
            // none either; `changeset_out_of_date` carries the same rule and the reason.
            _ => false,
        };
        if moved {
            match stale.iter_mut().find(|(sid, _)| sid == &id) {
                Some((_, paths)) => paths.push(path),
                None => stale.push((id, vec![path])),
            }
        }
    }
    Ok(stale)
}

/// The hash of a path as it is on disk now, or `None` when the file is gone.
///
/// The cache answers without reading for a file whose stat has not moved; a file that did move is
/// read and hashed, which is the only way to tell "edited back to the same bytes" from "edited".
fn disk_hash(
    root: &std::path::Path,
    known: &FxHashMap<String, (i64, i64, String)>,
    attrs: &crate::support::attributes::Rules,
    path: &str,
    now_ns: i64,
) -> Option<String> {
    let abs = root.join(path);
    if let Some(h) = crate::store::cache::cached_hash_if_unchanged(known, &abs, path, now_ns) {
        return Some(h);
    }
    let link = std::fs::symlink_metadata(&abs)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if link {
        return crate::store::walk::read_bytes(&abs)
            .ok()
            .map(|bytes| crate::store::hash_bytes(&bytes));
    }
    let bytes = std::fs::read(&abs).ok()?;
    // Through the same plan the scan uses. A `text`/`eol` rule stores LF in the object, so hashing
    // the raw CRLF bytes would call every Windows file stale and refuse a commit that is exactly
    // what the rule exists to make possible (found by the CRLF step of the gate, not by reasoning).
    let stored = crate::support::attributes::plan_for(attrs, path).stored(&bytes);
    Some(crate::store::hash_bytes(&stored))
}

/// The paths in one changeset that no longer match the disk, in path order.
///
/// `status` warns about these; this is the same question asked about a single changeset, because
/// committing is where the warning has to become a refusal. A changeset is a snapshot: committing
/// one whose file has moved on records the bytes from the moment `create` ran, and nothing in the
/// store or the history says so. Measured on 0.14.1: `create`, edit the file, `commit` printed
/// `committed ... (1 file(s))` and `show HEAD:a.txt` answered the old line while `cat a.txt`
/// answered the new one.
pub(crate) fn changeset_out_of_date(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    id: &str,
) -> ZResult<Vec<String>> {
    let recorded: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, new_hash FROM changeset_files WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(rusqlite::params![id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if recorded.is_empty() {
        return Ok(Vec::new());
    }
    // A changeset that recorded only some hunks of a file is deliberately behind the checkout for
    // that file: the hunks nobody named are still on disk. Committing it is the whole point of the
    // feature, so those paths are not a snapshot the disk moved past.
    let partial: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("SELECT path FROM staged_files WHERE changeset = ?1")?;
        let rows = stmt.query_map(rusqlite::params![id], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?
    };
    let known: FxHashMap<String, (i64, i64, String)> = crate::store::cache::load_cache(conn)?;
    let attrs = crate::support::attributes::Rules::load(root);
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let mut stale = Vec::new();
    for (path, wanted) in recorded {
        if partial.contains(&path) {
            continue;
        }
        // Only a file that exists on both sides can disagree. A path the changeset adds and the disk
        // never had is an API write (`POST /v1/changeset` carries its own content), and a path the
        // changeset deletes is gone by design; neither is evidence that the disk moved. What is left
        // is the case this exists for: the file was here when the snapshot ran and has changed since.
        let (Some(wanted), Some(on_disk)) =
            (wanted, disk_hash(root, &known, &attrs, &path, now_ns))
        else {
            continue;
        };
        if wanted != on_disk {
            stale.push(path);
        }
    }
    Ok(stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_store_has_no_schema() {
        // The genuine "no schema" answer, so a fix that reported `true` everywhere would fail here.
        // Not `mem_db`: that fixture creates the schema, which is the opposite of what this asks.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(!schema_present(&conn).unwrap());
        conn.execute(
            "CREATE TABLE changesets (id TEXT PRIMARY KEY, message TEXT NOT NULL)",
            [],
        )
        .unwrap();
        assert!(schema_present(&conn).unwrap());
    }

    #[test]
    fn a_store_that_cannot_be_read_is_an_error_not_an_empty_one() {
        // `unwrap_or(0)` turned every failure into "no schema", and `init_schema` then wrote a fresh
        // schema over a store it had never read. A file that is not a database is the reachable
        // stand-in: SQLite opens the handle and refuses the first query, which is exactly what a
        // corrupt store does.
        let dir = std::env::temp_dir().join(format!("gesta-cmdinit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("not-a-db");
        std::fs::write(&db, b"this is not a SQLite file\n").unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();

        let err = schema_present(&conn);
        assert!(
            err.is_err(),
            "a store that cannot be queried must report the error, not answer false"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(not(feature = "regex"))]
    #[test]
    fn a_build_without_the_scanner_refuses_a_commit_instead_of_passing_it() {
        // #324: the no-feature `refuse_secrets` returned `Ok(())`, so every commit path - which always
        // calls this - silently lost the secret gate. `secret scan` next door answers with a clear
        // Usage error for the same missing feature; failing open here was the inconsistency, and the
        // dangerous half of it.
        let dir = std::env::temp_dir().join(format!("gesta-nogate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();

        let err = refuse_secrets(&conn, &dir, "cs1")
            .expect_err("a build that cannot scan must refuse, not pass");
        let msg = format!("{}", err);
        assert!(
            msg.contains("no secret scanner") || msg.contains("regex"),
            "the refusal has to name the missing feature, got: {msg}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
