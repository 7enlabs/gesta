use std::collections::HashSet;
use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use crate::repo;
use crate::store::{
    ancestors, branch_head, current_branch, init_schema, open_db, set_state, sidecar,
};
use crate::support::error::{code_of, Code};
use crate::support::ops;
use crate::transport::http;
use crate::transport::remote;
use crate::{bad, now, open_repo, repo_dir, ZResult, ZF_DB};

use crate::cli::cli_remote::{
    clone_http, merge_fetched, pull_http, push_http, remote_url, restore_from_snapshot,
};
pub fn cmd_push(remote_name: &str, branch: Option<&str>) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    // `--branch` used to default to the literal "main", so a repository whose work was on any other
    // branch pushed the empty `main` that `init` creates, answered "already up to date", and exited 0.
    // Measured on a repository imported from git, whose branch is `master`:
    //
    //     remote push origin           -> "pushed 0 changeset(s) of main (already up to date)", rc 0
    //     remote push origin --branch master -> "pushed 3 changeset(s) of master", rc 0
    //
    // git pushes the branch you are on; so does this now.
    let named = match branch {
        Some(b) => b.to_string(),
        None => current_branch(&conn)?,
    };
    let branch = named.as_str();
    // A sparse clone's local history omits every path outside its scope. Pushing it would
    // advertise a branch tree missing those paths, so refuse before a hook or the network runs.
    if !crate::store::sparse::SparseScope::load(&conn)?.is_empty() {
        return Err(bad(
            "cannot push from a sparse clone: local history omits paths outside its sparse \
             scope; clone without --sparse or with a wider scope before pushing"
                .to_string(),
        ));
    }
    // Before anything leaves the machine. A pre-push hook is the last place a repository can refuse
    // to publish, and unlike a server-side check it can look at the whole local history.
    let push_root = crate::repo_root()?;
    crate::repo::hooks::run(&push_root, "pre-push", &[remote_name, branch])?;
    let url = remote_url(&conn, remote_name)?;

    if url.starts_with("s3://") {
        return push_s3(&conn, &url, branch);
    }

    if http::is_http_url(&url) {
        return push_http(&conn, root.as_path(), remote_name, &url, branch);
    }
    let path = remote::resolve_remote(&url);

    // The remote must already exist as a bare repository.
    if !crate::repo_dir(&path).is_dir() {
        remote::init_bare(&path, branch)?;
        println!("created remote repository at {}", path.display());
    }

    let remote_conn = open_db(&path)?;
    init_schema(&remote_conn)?;

    // What does the remote already have?
    let have: HashSet<String> = match branch_head(&remote_conn, branch) {
        Ok(Some(h)) => ancestors(&remote_conn, &h)?.into_iter().collect(),
        _ => HashSet::new(),
    };

    let bundle = remote::build_bundle(&conn, branch, &have)?;
    let n = bundle.changesets.len();

    // Serialise and parse back before applying. This is the real transport
    // path: skipping it would let a broken wire format pass locally and only
    // fail once two machines are involved.
    let wire = bundle.encode()?;
    let received = remote::Bundle::decode(&wire)?;
    let applied = remote::apply_bundle(&remote_conn, &received)?;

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

    println!(
        "pushed {} changeset(s) of {} to {} ({}, {} object(s))",
        applied,
        branch,
        remote_name,
        if n == 0 { "already up to date" } else { "new" },
        bundle.objects.len()
    );
    Ok(())
}

/// Push a branch to an S3 compatible bucket.
///
/// The object is the same bundle the filesystem and HTTP remotes use, so the wire
/// format keeps one definition. What changes is the transport: one PUT of the whole
/// bundle, signed with SigV4.
fn push_s3(conn: &Connection, url: &str, branch: &str) -> ZResult<()> {
    let (cfg, prefix) = crate::transport::s3::S3Config::from_url(url)?;
    let key = crate::transport::s3::key_for(&prefix, branch);

    // The object is the whole branch, not a delta onto something else.
    //
    // A filesystem or HTTP remote keeps its own database, so a bundle carrying only
    // the missing changesets lands on top of what is already there. A bucket does
    // not: the object is the only state, and writing a delta over it deletes the
    // history underneath. That was a real defect, found by pushing twice and
    // cloning: the clone had one changeset and was missing a file.
    //
    // So what the bucket holds decides only whether there is anything to do, never
    // what goes into the upload.
    // A bundle without a snapshot cannot serve a shallow clone, so its presence is
    // part of what makes the remote complete.
    let (remote_head, remote_count, remote_has_snapshot) = match cfg.get(&key)? {
        Some(bytes) => {
            let b = remote::Bundle::decode(&bytes)?;
            // Complete means the object can serve a shallow clone: it needs a
            // snapshot and every object that snapshot names. A snapshot whose
            // objects were never carried is as broken as no snapshot at all.
            let snap_ok = !b.snapshot.is_empty() && {
                let carried: HashSet<&str> = b
                    .objects
                    .iter()
                    .map(|(h, _)| h.as_str())
                    .chain(b.deltas.iter().map(|(h, _, _)| h.as_str()))
                    .collect();
                b.snapshot.iter().all(|(_, h)| carried.contains(h.as_str()))
            };
            (b.head, b.changesets.len() as i64, snap_ok)
        }
        None => (None, 0, false),
    };
    let local_head = branch_head(conn, branch)?;

    // A matching head is not proof the object is complete: an earlier push could
    // have written a bundle that names this head while carrying only part of the
    // history. The size check is cheap and turns a silent damaged remote into a
    // normal upload.
    let complete = match remote_head.as_deref() {
        Some(h) => crate::store::ancestors_bfs(conn, h)?.len() as i64 == remote_count,
        None => false,
    };
    if local_head.is_some() && local_head == remote_head && complete && remote_has_snapshot {
        println!("nothing to push, the bucket already has this branch");
        return Ok(());
    }

    let mut bundle = remote::build_bundle(conn, branch, &HashSet::new())?;
    // A bucket serves shallow clones, so the object always carries the head tree.
    // Without it a shallow clone cannot rebuild the working tree, because the
    // changesets that created the older files are exactly what a shallow cut removes.
    if let Some(head) = bundle.head.clone() {
        bundle.snapshot = crate::store::tree_at(conn, &head)?;
        // Every object the head tree names has to travel, even when no changeset in
        // the bundle mentions it. Those are exactly the objects a shallow cut would
        // otherwise leave behind.
        let mut carried: HashSet<String> = bundle
            .objects
            .iter()
            .map(|(h, _)| h.clone())
            .chain(bundle.deltas.iter().map(|(h, _, _)| h.clone()))
            .collect();
        for (path, hash) in &bundle.snapshot {
            if !carried.contains(hash) {
                // A shallow bundle carries the head tree explicitly, and that tree can hold a
                // binary file. Text first, then bytes.
                match crate::store::get_object(conn, hash) {
                    Ok(content) => bundle.objects.push((hash.clone(), content)),
                    Err(_) => {
                        let bytes = crate::store::get_object_bytes(conn, hash)
                            .map_err(|_| bad(format!("cannot bundle {} for {}", hash, path)))?;
                        bundle.binaries.push((hash.clone(), bytes));
                    }
                }
                bundle.hashes.push(hash.clone());
                carried.insert(hash.clone());
            }
        }
    }
    let n = bundle.changesets.len();
    let wire = bundle.encode()?;
    cfg.put(&key, &wire)?;
    println!(
        "pushed {} changesets to s3://{}/{} ({} bytes)",
        n,
        cfg.bucket,
        key,
        wire.len()
    );
    Ok(())
}

/// The head a pull merges: the tracking branch when it exists, else the head
/// the bundle itself names (#441). Only a missing row falls back: `branch_head`
/// errors when the row does not exist, so reading it with `?` never reached the
/// fallback and the first pull after a clone always failed. But a database
/// failure is not "no such branch" - the `.ok().flatten()` shape this replaced
/// swallowed every error, including a damaged store, and silently merged the
/// bundle head as if the tracking row simply did not exist yet. A failure that
/// is not `NotFound` surfaces here instead (correction 26944).
fn s3_remote_head(
    conn: &Connection,
    remote_name: &str,
    branch: &str,
    bundle_head: Option<String>,
) -> ZResult<String> {
    let tracking = match branch_head(conn, &format!("{remote_name}/{branch}")) {
        Ok(head) => head,
        Err(e) if matches!(code_of(e.as_ref()), Code::NotFound) => None,
        Err(e) => return Err(e),
    };
    tracking.or(bundle_head).ok_or_else(|| {
        bad(format!(
            "remote {} returned no head for {}",
            remote_name, branch
        ))
    })
}

/// Pull a branch from an S3 compatible bucket.
fn pull_s3(
    conn: &mut Connection,
    root: &Path,
    remote_name: &str,
    url: &str,
    branch: &str,
    author: &str,
) -> ZResult<()> {
    let (cfg, prefix) = crate::transport::s3::S3Config::from_url(url)?;
    let key = crate::transport::s3::key_for(&prefix, branch);
    let bytes = cfg
        .get(&key)?
        .ok_or_else(|| crate::bad(format!("the bucket has no object at {}", key)))?;
    let bundle = remote::Bundle::decode(&bytes)?;
    let n = bundle.changesets.len();
    // `false`: the branch head is NOT moved to the remote's here. It used to be, and that is the
    // defect #284 reports. `apply_bundle` with `move_branch = true` points the local branch at the
    // remote head directly, which:
    //
    //   - orphans any local commit the branch had, because it is no longer an ancestor of head.
    //     The changesets stay in the table, so nothing looks lost, but a later push does not send
    //     them and `log` no longer shows them.
    //   - leaves the worktree holding the old content while the head says otherwise, so `status`
    //     reports every file as different.
    //   - records no audit line, so `undo` cannot see the pull happened.
    //
    // The local and HTTP pull paths were fixed for this and the S3 path kept the old shape. With
    // `false` the incoming history lands, and the branch moves only through `merge_fetched`, which
    // is a real merge and drops nothing.
    let applied = remote::apply_bundle_opts(conn, &bundle, false)?;

    // The head the pull merges: the tracking branch when it exists, else the head the bundle
    // itself names (#441). `branch_head` errors when the row does not exist, so reading it with
    // `?` never reached the fallback and the first pull after a clone always failed - and nothing
    // in the pull flow ever created that row, so it could never recover on its own.
    //
    // The fallback is the bundle's head (a changeset id), not its branch (a name): the old
    // fallback stored the branch name as the tracking head, and `merge_branch` then received a
    // head that is not a changeset. With no head anywhere, say so clearly instead of merging
    // nothing, like the HTTP pull does.
    let remote_head = s3_remote_head(conn, remote_name, branch, bundle.head.clone())?;

    let current = current_branch(conn)?;
    let moved = if current == branch
        && branch_head(conn, &current)?.as_deref() != Some(remote_head.as_str())
    {
        merge_fetched(conn, root, remote_name, branch, &remote_head, author)?
    } else {
        false
    };
    repo::materialise(conn, root, &current)?;

    // The same two derived tables a local pull rebuilds, which this path skipped. A bundle carries
    // history, not this store's index over it: blame ranges are derived from the changesets, and the
    // branch tree is what `status` and `fsck` read. Without them a file pulled from S3 answered
    // "never committed" and `fsck` reported the branch tree as stale.
    // Reported, not returned: the history is already in place and the head has already moved, so
    // failing here would describe a successful transfer as a failed one. That is the shape #330
    // fixed and this is the same defect one layer down.
    // Blame is recorded as owed and built when a path is first read.
    if let Err(e) = crate::repo::blame::mark_blame_pending(conn) {
        eprintln!("recording pending blame after this transfer failed: {}", e);
    }
    crate::store::refresh_branch_tree(conn, branch)?;

    let head = branch_head(conn, branch)?.unwrap_or_else(|| "(none)".to_string());
    // The audit line the other two pull paths write. Without it `undo` and the operation log had no
    // record that this pull happened at all.
    ops::record(conn, "pull", Some(&head), Some(remote_name))?;
    println!(
        "pulled {} changesets from s3://{}/{} ({} applied, merged: {}, branch now {})",
        n, cfg.bucket, key, applied, moved, head
    );
    Ok(())
}

pub fn cmd_pull(remote_name: &str, branch: &str, author: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let url = remote_url(&conn, remote_name)?;

    if url.starts_with("s3://") {
        let mut conn = conn;
        return pull_s3(&mut conn, &root, remote_name, &url, branch, author);
    }

    if http::is_http_url(&url) {
        return pull_http(&conn, &root, remote_name, &url, branch, author);
    }
    let path = remote::resolve_remote(&url);

    let remote_conn = open_db(&path)?;
    let remote_head = branch_head(&remote_conn, branch)?
        .ok_or_else(|| bad(format!("remote {} has no branch {}", remote_name, branch)))?;

    let bundle = remote::build_bundle(&remote_conn, branch, &HashSet::new())?;
    let received = remote::Bundle::decode(&bundle.encode()?)?;
    let applied = remote::apply_bundle_opts(&conn, &received, false)?;

    let current = current_branch(&conn)?;
    if current == branch && branch_head(&conn, &current)?.as_deref() != Some(remote_head.as_str()) {
        merge_fetched(&conn, &root, remote_name, branch, &remote_head, author)?;
    }
    repo::materialise(&conn, &root, &current)?;

    // Blame ranges arrive with the changesets, never with the bundle: they are this store's index
    // over the history, derived from it, so a pull has to derive them the same way a clone does.
    // Without this a pulled file answered "never committed" on the side that received it.
    // Reported, not returned: see the note on the S3 pull path above.
    // Blame is recorded as owed and built when a path is first read.
    if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
        eprintln!("recording pending blame after this transfer failed: {}", e);
    }

    // The branch tree is the other derived table a bundle does not carry. A pull moves the head but
    // left this describing the changesets that arrived before it, and `fsck` reported the gap as
    // `STALE tree for branch origin/main: 0 row(s) stored, 2 in history`. Rebuilding costs one pass
    // over the history and is what a clone already does through `restore_worktree`.
    crate::store::refresh_branch_tree(&conn, branch)?;

    ops::record(&conn, "pull", Some(&remote_head), Some(remote_name))?;
    println!(
        "pulled {} changeset(s) from {} into {}",
        applied, remote_name, branch
    );
    Ok(())
}

pub fn cmd_clone(
    url: &str,
    dir: &str,
    token: Option<&str>,
    pin: Option<&str>,
    branch: Option<&str>,
    depth: Option<usize>,
    sparse: &[String],
) -> ZResult<()> {
    let target = Path::new(dir);
    if crate::repo_dir(target).is_dir() {
        return Err(bad(format!("{} already contains a repository", dir)));
    }
    fs::create_dir_all(target)?;

    if url.starts_with("s3://") {
        if !sparse.is_empty() {
            return Err(bad(
                "sparse clone is not supported on s3://; use an http:// remote".to_string(),
            ));
        }
        return clone_s3(url, target, branch, depth);
    }

    if http::is_http_url(url) {
        return clone_http(url, target, token, pin, branch, depth, sparse);
    }

    // Local clone copies the SQLite database and hardlinks sidecar objects, which keeps the
    // per-file definition of the scope (and its blobs) available without a bundle. Depth and
    // sparse both narrow a bundle, so those go through the path below. (P4.6)
    if depth.is_none() && sparse.is_empty() {
        return clone_local(url, target, branch, pin);
    }

    let remote_path = remote::resolve_remote(url);
    if !crate::repo_dir(&remote_path).is_dir() {
        return Err(bad(format!("no repository at {}", remote_path.display())));
    }
    let remote_conn = open_db(&remote_path)?;
    // `--branch` names what to check out. Without one, `main` when the remote has it.
    let branch = match branch {
        Some(b) => {
            if branch_head(&remote_conn, b)?.is_none() {
                return Err(bad(format!(
                    "the remote has no branch {}; `gesta remote ls` lists what it holds",
                    b
                )));
            }
            b.to_string()
        }
        None => pick_main_branch(&remote_conn)?,
    };
    // Cut while building, not after.
    //
    // `build_bundle` then `truncate_bundle` looked equivalent and is not: `build_bundle` passes
    // `None` for the depth, and the head snapshot is only filled when a depth is Some. So the
    // snapshot was empty, `truncate_bundle` had nothing to preserve, and the clone fell through to
    // `restore_worktree` - which can only write files the surviving changesets mention. A local
    // `clone --depth 1` therefore produced a repository missing every file created by an older
    // changeset, which is a broken checkout rather than a short history (#444).
    //
    // `git clone --depth 1` keeps the whole tree and truncates only the history; the snapshot is
    // what makes that possible here, so the depth has to reach the builder.
    let received = if sparse.is_empty() {
        remote::build_bundle_with_depth(&remote_conn, &branch, &HashSet::new(), depth)?
    } else {
        remote::build_bundle_sparse(&remote_conn, &branch, &HashSet::new(), depth, sparse)?
    };

    let zf = repo_dir(target);
    fs::create_dir_all(&zf)?;
    let conn = open_db(target)?;
    init_schema(&conn)?;
    remote::apply_bundle(&conn, &received)?;
    set_state(&conn, "current_branch", &branch)?;
    if !sparse.is_empty() {
        crate::store::sparse::SparseScope {
            patterns: sparse.to_vec(),
        }
        .save(&conn)?;
    }
    conn.execute(
        "INSERT INTO remotes(name, url, pin) VALUES('origin', ?1, ?2)
         ON CONFLICT(name) DO UPDATE SET url = excluded.url, pin = excluded.pin",
        rusqlite::params![url, pin],
    )?;

    // A shallow clone restores from the snapshot the bundle carried, because cutting the chain
    // removes the changesets that created the older files. Walking what remains produced 5 files
    // out of 200 on the s3 path, which is why the snapshot exists there; this branch had the same
    // shape of bug waiting for the first `--depth` anyone passed it.
    let written = if received.snapshot.is_empty() {
        repo::restore_worktree(&conn, target, &branch)?.0
    } else {
        restore_from_snapshot(&conn, target, &received.snapshot)?
    };

    // Blame is derived, and a bundle carries changesets and objects but not the ranges: those are
    // this store's own index over the history, not part of what a git-shaped transfer moves. The
    // git import path learned this first (`git_bridge.rs` calls the same function), and the two
    // remote paths were still answering "never committed" for every file a clone brought in.
    // Deriving them once here costs a pass over the newest version of each path.
    // Blame is recorded as owed and built when a path is first read.
    if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
        eprintln!("recording pending blame after this transfer failed: {}", e);
    }

    println!(
        "cloned {} into {} ({} changeset(s), {} file(s) on disk)",
        url,
        dir,
        received.changesets.len(),
        written
    );
    Ok(())
}

/// Clone a local repository by copying the SQLite database and hardlinking sidecar objects.
/// No bundle is built, so large objects are not duplicated on disk.
/// Hardlink every file under one store directory into another, copying when the filesystem refuses.
///
/// The layout is two levels deep (`ab/cdef...`), so a loop over the top level sees directories, not
/// files: the previous version tried to hardlink the directory itself and never shared a single
/// object. Recursing is what makes the sharing real, and it is also what lets the same helper serve
/// the chunk directory.
fn hardlink_store_tree(from: &std::path::Path, to: &std::path::Path) -> ZResult<()> {
    if !from.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let rel = src
            .strip_prefix(from)
            .map_err(|e| bad(format!("bad store path: {e}")))?;
        let dst = to.join(rel);
        if src.is_dir() {
            hardlink_store_tree(&src, &dst)?;
            continue;
        }
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        if dst.exists() {
            continue;
        }
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn clone_local(url: &str, target: &Path, branch: Option<&str>, pin: Option<&str>) -> ZResult<()> {
    let remote_path = remote::resolve_remote(url);
    if !crate::repo_dir(&remote_path).is_dir() {
        return Err(bad(format!("no repository at {}", remote_path.display())));
    }

    // Determine the branch to check out before copying anything.
    let remote_conn = open_db(&remote_path)?;
    let branch = match branch {
        Some(b) => {
            if branch_head(&remote_conn, b)?.is_none() {
                return Err(bad(format!(
                    "the remote has no branch {}; `gesta remote ls` lists what it holds",
                    b
                )));
            }
            b.to_string()
        }
        None => pick_main_branch(&remote_conn)?,
    };
    drop(remote_conn);

    // Copy the SQLite database. The files live in `<root>/.gesta/`: gesta.db plus its
    // WAL and shared-memory sidecars when a writer is active. Copying the .db alone
    // while the source is in WAL mode can miss committed rows still in gesta.db-wal,
    // so all three travel together.
    let remote_zf = repo_dir(&remote_path);
    let target_zf = repo_dir(target);
    fs::create_dir_all(&target_zf)?;
    for suffix in ["", "-wal", "-shm"] {
        let src = remote_zf.join(format!("{}{}", ZF_DB, suffix));
        if src.exists() {
            fs::copy(&src, target_zf.join(format!("{}{}", ZF_DB, suffix)))?;
        }
    }

    // Hardlink sidecar objects: no data is copied, both repositories share the same
    // object files on disk. If either side later writes a new object, it goes to its
    // own path (write() creates a temp file and renames, never modifying in place).
    // Share the store's files instead of copying them: sidecar objects and chunk files are both
    // content-addressed and immutable, which is exactly what a hardlink can share.
    hardlink_store_tree(&sidecar::dir(&remote_path), &sidecar::dir(target))?;
    hardlink_store_tree(
        &crate::store::chunks::dir(&remote_path),
        &crate::store::chunks::dir(target),
    )?;

    // Open the copied database and fix up the remote entry.
    let conn = open_db(target)?;
    init_schema(&conn)?;
    conn.execute(
        "INSERT INTO remotes(name, url, pin) VALUES('origin', ?1, ?2)
         ON CONFLICT(name) DO UPDATE SET url = excluded.url, pin = excluded.pin",
        rusqlite::params![url, pin],
    )?;
    set_state(&conn, "current_branch", &branch)?;

    // Restore the working tree from the head snapshot (all objects already exist
    // in the database, so restore_worktree will find them).
    let written = repo::restore_worktree(&conn, target, &branch)?.0;

    // Blame is recorded as owed and built when a path is first read.
    if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
        eprintln!("recording pending blame after this transfer failed: {}", e);
    }

    println!(
        "cloned {} into {} ({} file(s) on disk, hardlinked sidecar and chunk files)",
        url,
        target.display(),
        written
    );
    Ok(())
}

/// Clone a branch from an S3 compatible bucket into an empty directory.
///
/// A bucket holds one bundle per branch and the name has no wildcard, so a clone
/// needs a branch. `--branch` names it and `main` is the default, because every
/// repository starts there. `--pin` is not involved: it is a certificate
/// fingerprint, and using it as a branch name here made the documented flag do the
/// opposite of what it says on this path while doing something else on the other two.
fn clone_s3(url: &str, target: &Path, branch: Option<&str>, depth: Option<usize>) -> ZResult<()> {
    let (cfg, prefix) = crate::transport::s3::S3Config::from_url(url)?;

    let branch = branch.unwrap_or("main").to_string();
    let key = crate::transport::s3::key_for(&prefix, &branch);
    let bytes = cfg.get(&key)?.ok_or_else(|| {
        crate::bad(format!(
            "no object at s3://{}/{} (a clone needs the branch name, pass --branch <name>)",
            cfg.bucket, key
        ))
    })?;
    let mut bundle = remote::Bundle::decode(&bytes)?;

    // A shallow clone keeps only the newest part of what the bucket holds. The
    // cut is recorded in the bundle so the receiver can tell a boundary from damage.
    if let Some(d) = depth {
        bundle = remote::truncate_bundle(&bundle, d)?;
    }

    let zf = repo_dir(target);
    fs::create_dir_all(&zf)?;
    let conn = open_db(target)?;
    init_schema(&conn)?;
    remote::apply_bundle(&conn, &bundle)?;
    let branch = if bundle.branch.is_empty() {
        branch
    } else {
        bundle.branch.clone()
    };
    set_state(&conn, "current_branch", &branch)?;
    // An s3:// URL carries no certificate pin: TLS termination is the bucket's, and a fingerprint
    // stored here would be a value nothing reads.
    conn.execute(
        "INSERT INTO remotes(name, url, pin) VALUES('origin', ?1, NULL)
         ON CONFLICT(name) DO UPDATE SET url = excluded.url",
        rusqlite::params![url],
    )?;

    // A shallow clone restores from the snapshot the bundle carried, because cutting
    // the chain removed the changesets that created the older files. Walking what
    // remains produced 5 files out of 200, which is why the snapshot exists.
    let written = if bundle.snapshot.is_empty() {
        repo::restore_worktree(&conn, target, &branch)?.0
    } else {
        restore_from_snapshot(&conn, target, &bundle.snapshot)?
    };

    // Same reason as the bundle path above: blame ranges are this store's index, not part of what
    // the transfer carries, so they have to be derived on arrival.
    // Blame is recorded as owed and built when a path is first read.
    if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
        eprintln!("recording pending blame after this transfer failed: {}", e);
    }

    println!(
        "cloned {} into {} ({} changeset(s), {} file(s) on disk{})",
        url,
        target.display(),
        bundle.changesets.len(),
        written,
        if bundle.shallow_root.is_some() {
            format!(
                ", shallow at {}",
                bundle
                    .changesets
                    .first()
                    .map(|c| c.id.as_str())
                    .unwrap_or("-")
            )
        } else {
            String::new()
        }
    );
    Ok(())
}

/// Prefer `main` if it exists, otherwise the oldest branch (by created_at).
fn pick_main_branch(conn: &Connection) -> ZResult<String> {
    // First try to find main.
    if let Ok(Some(name)) = conn
        .query_row("SELECT name FROM branches WHERE name = 'main'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()
    {
        return Ok(name);
    }
    // Fall back to oldest branch, which is what the old code did.
    conn.query_row(
        // `rowid` breaks the tie: branches created in the same second share `created_at`, and without
        // it SQLite is free to return either one, which makes "the oldest branch" a coin toss. A
        // remote that has no `main` falls back to this, so the branch a clone lands on would vary
        // between runs.
        "SELECT name FROM branches ORDER BY created_at, rowid LIMIT 1",
        [],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .ok_or_else(|| bad("remote has no branches"))
}

/// The server returns one `name\\thead` per line, ordered by name.
/// Prefer `main` if present, otherwise the first line.
pub(super) fn pick_main_from_listing(listing: &str) -> ZResult<String> {
    // A listing names a branch and its head, tab separated, with `-` for a branch that has none. A
    // store created here starts with an empty `main`, so `main<TAB>-` and `feature<TAB>cs...` can sit
    // in one listing: choosing by name alone picked the empty one, the server answered that branch's
    // bundle as 200 with zero bytes, and the decode reported `incomplete deflate stream` - a message
    // about compression for a question about which branch was asked for.
    //
    // So `main` wins only when it has a head. With exactly one other branch that has one, that branch
    // is the answer whatever it is called. With none, an empty repository is still an honest answer.
    let mut with_head: Vec<String> = Vec::new();
    for line in listing.lines() {
        let mut parts = line.split('\t');
        let Some(name) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let head = parts.next().unwrap_or("-").trim();
        if head == "-" || head.is_empty() {
            continue;
        }
        if name == "main" {
            return Ok(name.to_string());
        }
        with_head.push(name.to_string());
    }
    match with_head.len() {
        1 => Ok(with_head.remove(0)),
        0 => Ok("main".to_string()),
        _ => Err(bad(format!(
            "the remote has no changeset on `main` and {} other branch(es) with one ({}); list them \
             with `gesta remote ls <name>` and clone one with `--branch`",
            with_head.len(),
            with_head.join(", ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listing a store created here produces before anything is committed: an empty `main`
    /// beside a branch that has a head. Choosing by name alone picked the empty one, and the clone
    /// then reported `incomplete deflate stream` for a bundle that was simply zero bytes.
    #[test]
    fn a_clone_prefers_the_branch_that_has_a_changeset_over_an_empty_main() {
        let listing = "feature\tcsdfaeb0ac8027\nmain\t-\n";
        assert_eq!(pick_main_from_listing(listing).unwrap(), "feature");
    }

    #[test]
    fn a_main_that_has_a_changeset_still_wins_over_another_branch() {
        let listing = "feature\tcsaaa\nmain\tcsbbb\n";
        assert_eq!(pick_main_from_listing(listing).unwrap(), "main");
    }

    #[test]
    fn an_empty_remote_answers_main_and_lets_the_caller_say_so() {
        let listing = "main\t-\n";
        assert_eq!(pick_main_from_listing(listing).unwrap(), "main");
    }

    #[test]
    fn several_branches_with_no_main_names_them_instead_of_guessing() {
        let listing = "one\tcsaaa\ntwo\tcsbbb\nmain\t-\n";
        let e = pick_main_from_listing(listing).unwrap_err().to_string();
        assert!(e.contains("one") && e.contains("two"), "{e}");
        assert!(e.contains("--branch"), "{e}");
    }
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// A fake S3 endpoint: any GET returns the bytes currently in `body`,
    /// ignoring the SigV4 headers. The client only needs a 200 with a
    /// Content-Length it can verify (#154).
    fn serve_bundles(listener: TcpListener, body: Arc<Mutex<Vec<u8>>>, stop: Arc<AtomicBool>) {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !stop.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                req.extend_from_slice(&buf[..n]);
                                if req.windows(4).any(|w| w == b"\r\n\r\n") || req.len() > 65536 {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let bytes = body.lock().unwrap().clone();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&bytes);
                    let _ = stream.flush();
                    let _ = stream.shutdown(Shutdown::Both);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    }

    /// Stops the fake server on drop, so a failing test does not leave a
    /// thread polling behind.
    struct ServerGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ServerGuard {
        fn start(body: Arc<Mutex<Vec<u8>>>) -> (Self, u16) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let handle = {
                let body = body.clone();
                let stop = stop.clone();
                std::thread::spawn(move || serve_bundles(listener, body, stop))
            };
            (
                Self {
                    stop,
                    handle: Some(handle),
                },
                port,
            )
        }
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Sets process env vars for one test and restores them on drop. The
    /// values are test-only (a loopback endpoint, dummy keys), never real
    /// credentials. No other test in this binary reads these vars, which is
    /// what made the earlier env-writing S3 tests flaky; this one is the
    /// only writer.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, &str)]) -> Self {
            let saved = vars
                .iter()
                .map(|(k, v)| {
                    let old = std::env::var(k).ok();
                    // Same shape as the env setup in `cli/mod.rs` tests.
                    unsafe { std::env::set_var(k, v) };
                    (*k, old)
                })
                .collect();
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, old) in &self.saved {
                unsafe {
                    match old {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    #[test]
    fn first_s3_pull_after_s3_clone_creates_the_tracking_branch() {
        // #441: the first S3 pull after an S3 clone always failed with
        // `no such branch: origin/main`, because `pull_s3` read the tracking
        // branch with `?` before the fallback could run, and nothing in the
        // pull flow ever created that row. The clone below is the real
        // `clone_s3` against a fake bucket; the pull is the real `pull_s3`.
        let src = crate::store::tests::mem_db();
        crate::repo::tests::commit_files(&src, "c1", "one", &[("f.txt", "a\nb\nc\n")]);
        let bundle = remote::build_bundle(&src, "main", &HashSet::new()).unwrap();
        let body = Arc::new(Mutex::new(bundle.encode().unwrap()));
        let (server, port) = ServerGuard::start(body.clone());
        let _env = EnvGuard::set(&[
            ("GESTA_S3_ENDPOINT", &format!("http://127.0.0.1:{port}")),
            ("GESTA_S3_REGION", "us-east-1"),
            ("GESTA_S3_ACCESS_KEY", "testkey"),
            ("GESTA_S3_SECRET_KEY", "testsecret"),
        ]);

        let base = std::env::temp_dir().join(format!("gesta-s3-pull-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let dst = base.join("cloned");
        clone_s3("s3://bucket/", &dst, None, None).unwrap();

        let mut conn = open_db(&dst).unwrap();
        // The clone leaves no tracking branch behind: that is the state the
        // first pull has to survive.
        assert!(
            branch_head(&conn, "origin/main").is_err(),
            "the clone must not create origin/main; the pull has to"
        );

        // The remote advances: one more commit, then the bucket holds the new head.
        crate::repo::tests::commit_files(&src, "c2", "two", &[("f.txt", "a\nMAIN\nc\n")]);
        let bundle = remote::build_bundle(&src, "main", &HashSet::new()).unwrap();
        *body.lock().unwrap() = bundle.encode().unwrap();
        let head = branch_head(&src, "main").unwrap().unwrap();

        pull_s3(&mut conn, &dst, "origin", "s3://bucket/", "main", "t")
            .expect("the first S3 pull after an S3 clone must succeed");

        assert_eq!(
            branch_head(&conn, "origin/main").unwrap().as_deref(),
            Some(head.as_str()),
            "the pull must create the tracking branch at the remote head"
        );
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some(head.as_str()),
            "the local branch must move to the remote head"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join("f.txt")).unwrap(),
            "a\nMAIN\nc\n",
            "the worktree must hold the pulled content"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn s3_remote_head_falls_back_to_the_bundle_head_when_the_tracking_row_is_missing() {
        // #441: the tracking row does not exist after an S3 clone, so the
        // bundle head is the head the pull merges.
        let conn = crate::store::tests::mem_db();
        let head = s3_remote_head(&conn, "origin", "main", Some("cs123".to_string())).unwrap();
        assert_eq!(head, "cs123");
    }

    #[test]
    fn s3_remote_head_propagates_a_store_failure_instead_of_falling_back() {
        // #441 (correction 26944): only a missing row falls back. A damaged
        // store must surface as an error, not silently merge the bundle head
        // as if the tracking row simply did not exist yet.
        let conn = crate::store::tests::mem_db();
        conn.execute_batch("DROP TABLE branches").unwrap();
        let err = s3_remote_head(&conn, "origin", "main", Some("cs123".to_string())).unwrap_err();
        assert_ne!(
            crate::support::error::code_of(err.as_ref()),
            crate::support::error::Code::NotFound,
            "a store failure must not be mistaken for a missing row: {err}"
        );
    }
}
