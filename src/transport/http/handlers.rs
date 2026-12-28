use super::*;

/// Why a changeset request was refused.
pub(super) enum ChangeErr {
    Bad(String),
    Denied(String),
    /// The caller named a branch, path or changeset that is not there. Its request was well formed
    /// and the answer is "no", so it is not a server failure:
    ///
    ///     POST /v1/changeset {"branch": "nope"}  ->  used to be 500 "no such branch: nope"
    ///
    /// A caller reading 500 retries or opens a bug; a caller reading 404 fixes the name.
    NotFound(String),
    /// The caller's request was valid and the state it was built on is gone: same shape as the 409
    /// the bundle routes answer with, so a client handles both with one branch.
    Conflict(String),
    /// Another writer held the store's write lock for longer than `busy_timeout`, so this request
    /// was never attempted. Nothing is wrong with it and nothing has to be repaired: the same
    /// request answers normally once the writer finishes. It used to arrive as `Internal`, which
    /// answered 500 and told the caller to look for a bug in code that has none.
    Busy(String),
    Internal(String),
}

/// Turn a `gesta` error into the variant its code already names, instead of folding every failure
/// into `Internal`. `Code` classifies; folding threw the classification away at the last step.
pub(super) fn change_err(e: Box<dyn std::error::Error>) -> ChangeErr {
    use crate::support::error::Code;
    let message = e.to_string();
    let code = match e.downcast_ref::<crate::support::error::Error>() {
        Some(err) => err.code,
        // Not a `gesta` error. The store returns `Box<dyn Error>` and `?` boxes the driver's error
        // as it is, so a refused write reaches here as a bare `rusqlite::Error` - which is where
        // the one classification drivers do make, busy versus broken, would otherwise be lost.
        None => {
            return match e.downcast_ref::<rusqlite::Error>() {
                Some(err) if crate::store::is_busy(err) => ChangeErr::Busy(message),
                _ => ChangeErr::Internal(message),
            };
        }
    };
    match code {
        Code::NotFound | Code::PathNotFound => ChangeErr::NotFound(message),
        Code::Auth => ChangeErr::Denied(message),
        Code::Usage | Code::DirtyWorktree | Code::Unmerged | Code::NotARepo => {
            ChangeErr::Bad(message)
        }
        // A caller's build and the store disagree about the shape. It cannot be fixed by changing
        // the request, and it is not damage, so it is neither `Bad`... but `ChangeErr` has no
        // conflict arm and the server opens its own store before accepting requests, which makes
        // this branch nearly unreachable over HTTP. 400 with the message is honest enough here.
        Code::TooNew => ChangeErr::Bad(message),
        // A push prepared against a head the store no longer has. The bundle routes answer 409, so
        // this arm does too: one shape for a lost race, whichever route reported it.
        Code::Conflict => ChangeErr::Conflict(message),
        Code::Remote | Code::Corrupt | Code::Other => ChangeErr::Internal(message),
    }
}

/// Build a changeset straight from a JSON body, with no working copy.
///
/// This is the server side of "commit in memory": an agent running in a sandbox
/// sends `{branch, message, author, files: [{path, content}], delete: [path]}` and
/// the server writes blobs and a changeset without touching a checkout. Paths are
/// checked against the token's scope, so a token limited to `src/**` cannot write
/// outside it.
pub(super) fn create_changeset_from_json(
    root: &Path,
    payload: &crate::support::json::Json,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
    expected_head: Option<&str>,
) -> Result<crate::support::json::Json, ChangeErr> {
    use crate::support::json::{self, field, Json};

    let conn = crate::store::open_db(root).map_err(change_err)?;
    crate::store::init_schema(&conn).map_err(change_err)?;

    let message = field(payload, "message")
        .and_then(json::as_str)
        .ok_or_else(|| ChangeErr::Bad("message is required".into()))?;
    let author = field(payload, "author")
        .and_then(json::as_str)
        .unwrap_or(who);
    let branch = field(payload, "branch")
        .and_then(json::as_str)
        .unwrap_or("main");
    // A branch name is a single line and nothing else (#282).
    //
    // This is the highest-value place to check it: the value comes straight from the request body,
    // goes into `changesets.branch`, and is later written into an outgoing bundle. A newline here
    // used to reach `Bundle::encode` and inject extra records into what a pulling client applied,
    // including changeset rows with every field chosen by the caller. Refused at the edge so a
    // poisoned name never reaches the store, which is the only place it can do harm.
    if branch.is_empty() || branch.chars().any(|c| c.is_control()) {
        return Err(ChangeErr::Bad(format!(
            "branch {:?} is not a usable branch name: it must be non-empty and hold no control \
             characters",
            branch
        )));
    }
    // The branch scope, before anything is written (#155).
    //
    // This handler checked `permits` for every path and never checked the branch, so a token scoped
    // to `main` could create - and with `commit: true`, commit - a changeset on `release`. The push
    // route had the mirror-image gap (it checked the branch and not the paths), and the comment
    // there claimed this route "has always checked" the branch, which was the one thing it did not
    // do. The branch comes straight from the request body, so it is caller-controlled input.
    if let Some(g) = grant {
        if !g.permits_branch(branch) {
            audit_scope_refusal(
                root,
                &g.name,
                true,
                "POST",
                branch,
                "branch outside the scope",
            );
            return Err(ChangeErr::Denied(format!(
                "this token may not write branch {:?}; its scope is {}",
                branch,
                if g.branches.is_empty() {
                    "unrestricted".to_string()
                } else {
                    g.branches.join(", ")
                }
            )));
        }
    }
    let commit = field(payload, "commit")
        .map(|v| matches!(v, Json::Bool(true)))
        .unwrap_or(false);

    let mut files: Vec<(String, String)> = Vec::new();
    if let Some(Json::Arr(items)) = field(payload, "files") {
        for item in items {
            let path = field(item, "path")
                .and_then(json::as_str)
                .ok_or_else(|| ChangeErr::Bad("every file needs a path".into()))?;
            let content = field(item, "content")
                .and_then(json::as_str)
                .ok_or_else(|| ChangeErr::Bad(format!("{} needs content", path)))?;
            let path = crate::normalise(path);
            if !crate::support::paths::is_repo_relative(&path) {
                return Err(ChangeErr::Bad(format!("unsafe path {:?}", path)));
            }
            if files.iter().any(|(p, _)| p == &path) {
                return Err(ChangeErr::Bad(format!(
                    "{} appears twice in one changeset",
                    path
                )));
            }
            if let Some(g) = grant {
                if !g.permits(&path) {
                    audit_scope_refusal(
                        root,
                        &g.name,
                        false,
                        "POST",
                        &path,
                        "path outside the scope",
                    );
                    return Err(ChangeErr::Denied(format!(
                        "token {} may not write {}",
                        g.name, path
                    )));
                }
            }
            files.push((path, content.to_string()));
        }
    }

    let mut delete: Vec<String> = Vec::new();
    if let Some(Json::Arr(items)) = field(payload, "delete") {
        for item in items {
            let path = json::as_str(item)
                .ok_or_else(|| ChangeErr::Bad("delete entries must be strings".into()))?;
            let path = crate::normalise(path);
            if !crate::support::paths::is_repo_relative(&path) {
                return Err(ChangeErr::Bad(format!("unsafe delete path {:?}", path)));
            }
            if delete.iter().any(|p| p == &path) || files.iter().any(|(p, _)| p == &path) {
                return Err(ChangeErr::Bad(format!(
                    "{} appears more than once in one changeset",
                    path
                )));
            }
            if let Some(g) = grant {
                if !g.permits(&path) {
                    audit_scope_refusal(
                        root,
                        &g.name,
                        false,
                        "POST",
                        &path,
                        "path outside the scope",
                    );
                    return Err(ChangeErr::Denied(format!(
                        "token {} may not delete {}",
                        g.name, path
                    )));
                }
            }
            delete.push(path);
        }
    }

    if files.is_empty() && delete.is_empty() {
        return Err(ChangeErr::Bad("nothing to do: send files or delete".into()));
    }

    let behavior = if expected_head.is_some() || commit {
        rusqlite::TransactionBehavior::Immediate
    } else {
        rusqlite::TransactionBehavior::Deferred
    };
    let (result, committed) = crate::store::with_retry(|| {
        let tx = rusqlite::Transaction::new_unchecked(&conn, behavior)?;
        let result = crate::store::content::changeset_from_explicit_content_in_transaction(
            &tx,
            root,
            message,
            author,
            branch,
            &files,
            &delete,
            None,
            expected_head,
        )?;
        let committed = if commit {
            crate::repo::commit_one_in_transaction(&tx, &result.id)? > 0
        } else {
            false
        };
        tx.commit()?;
        Ok((result, committed))
    })
    .map_err(change_err)?;

    let out = vec![
        ("schema", Json::str(crate::support::json::WIRE_SCHEMA)),
        ("id", Json::str(result.id)),
        ("committed", Json::Bool(committed)),
        ("branch", Json::str(branch.to_string())),
        ("files", Json::int(result.paths.len() as i64)),
        (
            "paths",
            Json::arr(result.paths.iter().cloned().map(Json::str).collect()),
        ),
        (
            "skipped",
            Json::arr(result.skipped.iter().cloned().map(Json::str).collect()),
        ),
    ];

    Ok(Json::obj(out))
}

pub(super) fn list_branches(root: &Path) -> ZResult<String> {
    let conn = open_db(root)?;
    init_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT name, head FROM branches ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut out = String::new();
    for r in rows {
        let (name, head) = r?;
        out.push_str(&format!(
            "{}\t{}\n",
            name,
            head.unwrap_or_else(|| "-".into())
        ));
    }
    Ok(out)
}

/// The same bundle, cut to a depth the caller asked for.
///
/// `--depth` was accepted by `clone` and then dropped on this path: the client sent a plain bundle URL
/// and the server always built the whole history, so a shallow clone was as large as a full one and
/// the flag did nothing. It is honoured here.
/// A whole bundle as the bytes the streaming route sends.
///
/// The streaming route already keeps a built bundle on disk under `.gesta/bundles`, keyed by branch,
/// head, depth and the `have` set. The full-body route built and compressed the same bundle on every
/// call, so two concurrent clones of one branch each paid for the whole history twice. Reusing the
/// file makes a repeat request a file read.
pub(super) fn fetch_bundle_cached(
    root: &Path,
    branch: &str,
    have: &HashSet<String>,
    depth: Option<usize>,
    patterns: &[String],
) -> ZResult<Option<Vec<u8>>> {
    let Some(path) = ensure_bundle_file(root, branch, have, depth, patterns)? else {
        return Ok(None);
    };
    Ok(Some(std::fs::read(path)?))
}

/// Stream a bundle to a writer using chunked transfer encoding.
/// This avoids building the entire bundle in memory at once.
fn bundle_cache_path(
    root: &Path,
    branch: &str,
    head: Option<&str>,
    have: &HashSet<String>,
    depth: Option<usize>,
    patterns: &[String],
) -> ZResult<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let mut key = format!(
        "{}\0{}\0{}\0",
        branch,
        head.unwrap_or(""),
        depth.map(|d| d.to_string()).unwrap_or_default()
    );
    let mut names: Vec<&str> = have.iter().map(|s| s.as_str()).collect();
    names.sort_unstable();
    for name in names {
        key.push_str(name);
        key.push('\0');
    }
    if !patterns.is_empty() {
        key.push_str("sparse\0");
        for pattern in patterns {
            key.push_str(pattern);
            key.push('\0');
        }
    }
    let digest = Sha256::digest(key.as_bytes());
    let dir = crate::repo_dir(root).join("bundles");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}.bundle", hex::encode(digest))))
}

/// Build the bundle once and keep it on disk. A part request then reads a range instead of
/// rebuilding and re-compressing the whole history; a retry after a dropped response reads the
/// same bytes that the first response came from.
fn ensure_bundle_file(
    root: &Path,
    branch: &str,
    have: &HashSet<String>,
    depth: Option<usize>,
    patterns: &[String],
) -> ZResult<Option<std::path::PathBuf>> {
    let head = branch_head(&open_db(root)?, branch)?;
    let Some(head) = head else {
        return Ok(None);
    };
    let path = bundle_cache_path(root, branch, Some(&head), have, depth, patterns)?;
    // One build per cache key, not one per caller. Four concurrent clones of one branch used to
    // build and compress the same history four times; on a small runner that is a queue with extra
    // steps. The lock is per file, so different branches still build in parallel.
    let _lock = lock_bundle(&path)?;
    if path.exists() {
        return Ok(Some(path));
    }
    let conn = open_db(root)?;
    init_schema(&conn)?;
    let bundle = if patterns.is_empty() {
        remote::build_bundle_with_depth(&conn, branch, have, depth)?
    } else {
        remote::build_bundle_sparse(&conn, branch, have, depth, patterns)?
    };
    if branch_head(&conn, branch)?.as_deref() != Some(head.as_str()) {
        return Err(bad(
            "the branch moved while its bundle was being built; retry the clone".to_string(),
        ));
    }
    use std::io::Write as _;
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    {
        let mut file = std::fs::File::create(&tmp)?;
        bundle.write_to(&mut file)?;
        file.flush()?;
    }
    match std::fs::rename(&tmp, &path) {
        Ok(()) => {}
        Err(_) if path.exists() => {
            let _ = std::fs::remove_file(&tmp);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
    }
    Ok(Some(path))
}

/// Take the per-bundle build lock, so concurrent callers wait for one build instead of doing it
/// themselves.
///
/// The lock is advisory and per file: a second server on the same store waits too, and a process
/// that dies releases it with the descriptor. Windows has no `flock` here, so the build proceeds
/// unlocked and the rename below still keeps the cache consistent.
fn lock_bundle(path: &Path) -> ZResult<std::fs::File> {
    use std::fs::OpenOptions;
    let lock = path.with_extension("lock");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock)?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // Blocking: the holder is building the same bundle this caller needs, so waiting is the
        // work-saving answer. A panic unwinds and drops the file, which releases the lock.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(file)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fetch_bundle_stream<W: std::io::Write + ?Sized>(
    root: &Path,
    branch: &str,
    have: &HashSet<String>,
    depth: Option<usize>,
    patterns: &[String],
    offset: u64,
    limit: Option<u64>,
    writer: &mut W,
) -> ZResult<Option<()>> {
    use std::io::{Seek, SeekFrom};
    let Some(path) = ensure_bundle_file(root, branch, have, depth, patterns)? else {
        return Ok(None);
    };
    let mut file = std::fs::File::open(&path)?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    match limit {
        Some(n) => {
            let mut limited = file.take(n);
            std::io::copy(&mut limited, writer)?;
        }
        None => {
            std::io::copy(&mut file, writer)?;
        }
    }
    Ok(Some(()))
}

/// Scion principle 5, at the push endpoint: a push says which head it was prepared against, and
/// the server applies it only if that is still the head.
///
/// The ancestry check inside `receive_bundle` refuses the same race, and that one is authoritative:
/// it runs inside the transaction that moves the branch. This comparison exists so the answer
/// arrives before the body is decoded, with the two heads, instead of after every object has been
/// stored and the refusal has to explain itself in terms of ancestry.
///
/// `-` is the head of a branch that does not exist yet, the same spelling `/v1/branches` uses, so a
/// push that expects to create a branch also refuses if someone else created it first.
fn check_expect_head(
    branch: &str,
    previous: Option<&str>,
    expect_head: Option<&str>,
) -> Result<(), ApplyError> {
    let Some(expected) = expect_head else {
        return Ok(());
    };
    let actual = previous.unwrap_or("-");
    if expected != actual {
        return Err(ApplyError::Rejected(format!(
            "remote branch {} is at {} but this push was prepared against {}; pull first",
            branch, actual, expected
        )));
    }
    Ok(())
}

fn bundle_locked_path(
    conn: &rusqlite::Connection,
    bundle: &Bundle,
    who: &str,
) -> ZResult<Option<String>> {
    let now = crate::support::clock::unix_now();
    for (_, path, _, _) in &bundle.files {
        if let Some((locked_path, holder)) =
            crate::transport::lfs::lock_blocking(conn, path, who, now)?
        {
            return Ok(Some(format!(
                "{} is locked by {}; unlock it or push from the owner",
                locked_path, holder
            )));
        }
    }
    Ok(None)
}

/// Stream a bundle from a chunked request body directly into the store.
/// Reads chunked transfer encoding, zlib-decompresses, and applies incrementally.
/// Avoids holding the entire bundle in memory at once.
pub(super) fn receive_bundle_stream<R: std::io::Read + Send>(
    root: &Path,
    branch: &str,
    reader: R,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
    expect_head: Option<&str>,
) -> Result<String, ApplyError> {
    // Branch scope check first (same as receive_bundle)
    if let Some(g) = grant {
        if !g.permits_branch(branch) {
            audit_scope_refusal(root, who, true, "POST", branch, "branch outside the scope");
            return Err(ApplyError::Rejected(format!(
                "this token may not write branch {:?}; its scope is {}",
                branch,
                if g.branches.is_empty() {
                    "unrestricted".to_string()
                } else {
                    g.branches.join(", ")
                }
            )));
        }
    }

    // The head this push was prepared against, checked before the body is read at all.
    let conn = open_db(root)?;
    init_schema(&conn)?;
    let previous = branch_head(&conn, branch)?;
    check_expect_head(branch, previous.as_deref(), expect_head)?;

    // Stream-decode the bundle: decompress incrementally, store objects to DB immediately.
    // Avoids holding the entire decompressed bundle in memory at once. One transaction for the
    // whole stream: a commit per object dominated clone time on tens of thousands of objects.
    let tx = conn.unchecked_transaction()?;
    let bundle = Bundle::decode_stream(reader, &tx)?;
    tx.commit()?;

    if bundle.branch != branch {
        return Err(ApplyError::Rejected(format!(
            "this bundle is for branch {:?} but was pushed to {:?}; push it to the branch it names",
            bundle.branch, branch
        )));
    }

    let conn = open_db(root)?;
    init_schema(&conn)?;

    if let Some(g) = grant {
        let mut offending: Option<String> = None;
        for (path, ..) in &bundle.versions {
            if !g.permits(path) {
                offending = Some(path.clone());
                break;
            }
        }
        if offending.is_none() {
            for (path, ..) in &bundle.files {
                if !g.permits(path) {
                    offending = Some(path.clone());
                    break;
                }
            }
        }
        if let Some(path) = offending {
            audit_scope_refusal(root, who, false, "POST", &path, "path outside the scope");
            return Err(ApplyError::Rejected(format!(
                "this token may not write {:?}; its scope is {}",
                path,
                if g.scope.is_empty() {
                    "unrestricted".to_string()
                } else {
                    g.scope.join(", ")
                }
            )));
        }
    }

    let applied = match remote::apply_bundle_checked(
        &conn,
        &bundle,
        remote::HeadExpect::of(previous.as_deref()),
        &|tx, b| bundle_locked_path(tx, b, who),
    ) {
        Ok(n) => n,
        Err(e) => {
            if let Some(moved) = e.downcast_ref::<remote::HeadMoved>() {
                return Err(ApplyError::Rejected(moved.message.clone()));
            }
            if let Some(locked) = e.downcast_ref::<remote::LockBlocked>() {
                return Err(ApplyError::Rejected(locked.message.clone()));
            }
            // Not a moved head, so it is the apply itself that failed; `From` decides whether that
            // is a busy store or a real refusal.
            return Err(ApplyError::from(e));
        }
    };
    let head = branch_head(&conn, branch)?;
    let head_str = head.as_deref().unwrap_or("-");

    log_access(
        root,
        who,
        "push",
        branch,
        &format!("{} changesets, head {}", applied, head_str),
    );

    Ok(format!("applied {}\nhead {}\n", applied, head_str))
}

pub enum ApplyError {
    /// The push would lose changes: the remote head is not an ancestor.
    Rejected(String),
    /// The store's write lock was held past `busy_timeout`. The bundle was not applied and nothing
    /// was lost: the same push succeeds once the writer finishes, so the answer is 503, not 400.
    Busy(String),
    Other(Box<dyn std::error::Error>),
}

/// Without this the message a `Rejected` carries cannot be read at all, so the refusal a caller sees
/// is whatever the outer layer prints about the type. That is how a scope refusal reached the client
/// as an unhelpful generic error while the sentence explaining it sat in the variant.
impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::Rejected(m) => write!(f, "{m}"),
            ApplyError::Busy(m) => write!(f, "{m}"),
            ApplyError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl From<Box<dyn std::error::Error>> for ApplyError {
    fn from(e: Box<dyn std::error::Error>) -> Self {
        // The store boxes its driver errors, so the busy half of `rusqlite`'s own classification is
        // still inside the box; reading it here is what keeps it out of the 400 "Bad Request" that
        // says the bundle was malformed.
        if let Some(err) = e.downcast_ref::<rusqlite::Error>() {
            if crate::store::is_busy(err) {
                return ApplyError::Busy(e.to_string());
            }
        }
        ApplyError::Other(e)
    }
}

impl From<rusqlite::Error> for ApplyError {
    fn from(e: rusqlite::Error) -> Self {
        if crate::store::is_busy(&e) {
            return ApplyError::Busy(e.to_string());
        }
        ApplyError::Other(Box::new(e))
    }
}

pub(super) fn receive_bundle(
    root: &Path,
    branch: &str,
    body: &[u8],
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
    expect_head: Option<&str>,
) -> Result<String, ApplyError> {
    // The grant's branch scope, asked before the bundle is decoded or applied. The JSON changeset
    // route has always checked it; this route checked only the role, so a token scoped to one branch
    // could push to any other, and the branch is the part a mistake costs the most to undo. Checked
    // first so a refused push writes nothing, rather than being undone afterwards.
    if let Some(g) = grant {
        if !g.permits_branch(branch) {
            audit_scope_refusal(root, who, true, "POST", branch, "branch outside the scope");
            return Err(ApplyError::Rejected(format!(
                "this token may not write branch {:?}; its scope is {}",
                branch,
                if g.branches.is_empty() {
                    "unrestricted".to_string()
                } else {
                    g.branches.join(", ")
                }
            )));
        }
    }
    // The head the client read, compared before the body is decoded and before anything at all is
    // written. The same comparison runs again inside the writing transaction, together with the
    // fast-forward rule (apply_bundle_checked): that one is what makes the push a compare-and-swap,
    // because between this read and the write another push can land. This one is here to answer
    // early, with the two heads, without reading a body that may not decode.
    {
        let conn = open_db(root)?;
        init_schema(&conn)?;
        let previous = branch_head(&conn, branch)?;
        check_expect_head(branch, previous.as_deref(), expect_head)?;
    }

    let bundle = Bundle::decode(body)?;

    // The branch the caller asked for and the branch the bundle claims to be must be the same.
    //
    // Everything above this line is checked against `branch`, the URL parameter: the grant's branch
    // scope, and later the head expectation. `apply_bundle` writes to `bundle.branch`, the branch
    // named inside the body. With `?branch=main` and a bundle claiming `branch=release`, the scope
    // check examined main while the write landed on release, so a token scoped to one branch could
    // push to another; and because the head comparison looked at main, a non-fast-forward move of
    // release was never caught, and the rollback the code then had reset main - a no-op - leaving
    // release moved anyway.
    //
    // Rerouting the check to `bundle.branch` would fix the head comparison and leave the scope hole
    // open, since the grant was already consulted for the URL branch. Rerouting the scope check as
    // well would mean trusting a field the caller chose to decide which scope applies to them. The
    // two names have no legitimate reason to differ: `bundle_url` and every client set the query
    // parameter from the same branch they put in the bundle, so a mismatch is a broken or hostile
    // request, and refusing it here is the only answer that leaves no branch moved and no scope
    // escaped.
    if bundle.branch != branch {
        return Err(ApplyError::Rejected(format!(
            "this bundle is for branch {:?} but was pushed to {:?}; push it to the branch it names",
            bundle.branch, branch
        )));
    }

    let conn = open_db(root)?;
    init_schema(&conn)?;

    // The path scope, before anything is written (#149).
    //
    // This route checked the role and the branch scope and never asked about paths, so a token
    // issued for `docs/**` pushed any file it liked through the most capable push endpoint there is,
    // while the JSON changeset route and git-receive-pack both refused it. The scope a token was
    // issued with was silently void here, and the caller had no way to know.
    //
    // Every path in the bundle, not just the ones that differ from what the server holds: the cost
    // is a glob per version row and the alternative is deciding which rows "count", which is the
    // question this is here to answer. Checked before `apply_bundle` so a refused push writes
    // nothing; the fast-forward rule is enforced inside the same transaction as the write, which is
    // why a scope refusal can now be a plain error return rather than a rollback.
    if let Some(g) = grant {
        let mut offending: Option<String> = None;
        for (path, ..) in &bundle.versions {
            if !g.permits(path) {
                offending = Some(path.clone());
                break;
            }
        }
        if offending.is_none() {
            for (path, ..) in &bundle.files {
                if !g.permits(path) {
                    offending = Some(path.clone());
                    break;
                }
            }
        }
        if let Some(path) = offending {
            audit_scope_refusal(root, who, false, "POST", &path, "path outside the scope");
            return Err(ApplyError::Rejected(format!(
                "this token may not write {:?}; its scope is {}",
                path,
                if g.scope.is_empty() {
                    "unrestricted".to_string()
                } else {
                    g.scope.join(", ")
                }
            )));
        }
    }

    let previous = branch_head(&conn, branch)?;

    // Apply and check in one writing transaction. The expectation is the head this request read
    // above: if another push moved the branch in between, this push is refused instead of
    // overwriting it, and the fast-forward rule is enforced before the head moves rather than by
    // rolling it back afterwards (a rollback could undo a push that landed in the meantime).
    let applied = match remote::apply_bundle_checked(
        &conn,
        &bundle,
        remote::HeadExpect::of(previous.as_deref()),
        &|tx, b| bundle_locked_path(tx, b, who),
    ) {
        Ok(n) => n,
        Err(e) => {
            if let Some(moved) = e.downcast_ref::<remote::HeadMoved>() {
                return Err(ApplyError::Rejected(moved.message.clone()));
            }
            if let Some(locked) = e.downcast_ref::<remote::LockBlocked>() {
                return Err(ApplyError::Rejected(locked.message.clone()));
            }
            // Not a moved head, so it is the apply itself that failed; `From` decides whether that
            // is a busy store or a real refusal.
            return Err(ApplyError::from(e));
        }
    };

    // The served repository must show the pushed files on disk, otherwise
    // `status` inside the origin directory reports them as deleted.
    crate::repo::materialise(&conn, root, branch)?;

    // A push brings history the same way an import does, so the blame it owes is
    // recorded rather than rebuilt here: the reader builds the path it asks about.
    if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
        eprintln!("recording pending blame after push failed: {}", e);
    }

    let head = branch_head(&conn, branch)?.unwrap_or_else(|| "-".into());
    log_access(
        root,
        who,
        "push",
        branch,
        &format!("{} changesets, head {}", applied, head),
    );
    Ok(format!("applied {}\nhead {}\n", applied, head))
}
