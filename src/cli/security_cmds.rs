use super::*;

/// Scan the working tree, or the stored history, for anything that looks like a credential.
///
/// The commit path refuses one changeset at a time. This answers the other question a person asks
/// after the fact: what is already in here, and how long has it been there. It reads the objects
/// that are stored, so a secret that was committed and deleted still shows up with the changeset
/// that introduced it, which is exactly the finding a commit-time check cannot produce.
#[cfg(feature = "regex")]
pub fn cmd_secret_scan(history: bool, json: bool) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let mut scanner = crate::support::leak::Scanner::default();
    scanner.load_allowlist(&root);

    // path -> the changeset a finding was first seen in. The newest is not interesting; the oldest
    // is, because that is the one that has to be reverted.
    let mut findings: Vec<(String, crate::support::leak::Finding)> = Vec::new();
    let mut scanned = 0usize;

    if history {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT fv.path, fv.hash, fv.changeset_id
             FROM file_versions fv JOIN objects o ON o.hash = fv.hash
             ORDER BY fv.path, fv.version",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (path, hash, _cs) = row?;
            if !crate::support::leak::worth_scanning(&path) {
                continue;
            }
            let body = match crate::store::get_object(&conn, &hash) {
                Ok(b) => b,
                Err(_) => continue,
            };
            scanned += 1;
            findings.extend(
                scanner
                    .scan_text(&path, &body)
                    .into_iter()
                    .map(|f| (path.clone(), f)),
            );
        }
    } else {
        // The files on disk, which is what the doc comment and the JSON label both promise (#328).
        //
        // This branch used to read the branch head's tree out of the object store and never touch the
        // filesystem, while labelling itself "working tree". So a secret added to a file and not yet
        // committed - the exact thing somebody runs this to catch before committing - was invisible,
        // and a file deleted from disk was still scanned from the store.
        //
        // The walk uses the same skip rules and the same ignore file as `status`, so "the working
        // tree" means one thing across the commands.
        let rules = crate::repo::load_ignore_rules(&root, &conn)?;
        let attrs = crate::support::attributes::Rules::load(&root);
        let listed = crate::store::cache::scan_with_cache(&conn, &root, &rules, &attrs)?;
        for f in &listed.files {
            if !crate::support::leak::worth_scanning(&f.rel) {
                continue;
            }
            // Bytes from disk, decoded lossily: a binary file is skipped by `worth_scanning`, and a
            // file that is not valid UTF-8 still has text in it worth reading.
            let body = match std::fs::read(root.join(&f.rel)) {
                Ok(b) => String::from_utf8_lossy(&b).to_string(),
                Err(_) => continue,
            };
            scanned += 1;
            findings.extend(
                scanner
                    .scan_text(&f.rel, &body)
                    .into_iter()
                    .map(|x| (f.rel.clone(), x)),
            );
        }
    }

    // One row per fingerprint. A secret committed and never edited appears once per version
    // otherwise, and a report that repeats the same key fifty times buries the tenth secret.
    let mut seen = std::collections::HashSet::new();
    findings.retain(|(_, f)| seen.insert(f.fingerprint.clone()));

    if json {
        let items = findings
            .iter()
            .map(|(_, f)| {
                crate::support::json::Json::obj(vec![
                    ("rule", crate::support::json::Json::str(f.rule.clone())),
                    ("path", crate::support::json::Json::str(f.path.clone())),
                    ("line", crate::support::json::Json::int(f.line as i64)),
                    (
                        "redacted",
                        crate::support::json::Json::str(f.redacted.clone()),
                    ),
                    (
                        "fingerprint",
                        crate::support::json::Json::str(f.fingerprint.clone()),
                    ),
                    (
                        "entropy",
                        match f.entropy {
                            Some(e) => crate::support::json::Json::str(format!("{:.2}", e)),
                            None => crate::support::json::Json::Null,
                        },
                    ),
                ])
            })
            .collect();
        crate::cli::emit_object(vec![
            (
                "scope",
                crate::support::json::Json::str(if history { "history" } else { "working tree" }),
            ),
            ("scanned", crate::support::json::Json::int(scanned as i64)),
            (
                "findings",
                crate::support::json::Json::int(findings.len() as i64),
            ),
            ("items", crate::support::json::Json::arr(items)),
        ]);
        return Ok(());
    }

    if findings.is_empty() {
        println!("no secrets found ({} object(s) scanned)", scanned);
        return Ok(());
    }
    println!(
        "{} possible secret(s) in {} object(s):",
        findings.len(),
        scanned
    );
    for (_, f) in &findings {
        println!("  {}", f);
        if let Some(e) = f.entropy {
            println!("      entropy {:.2}   fingerprint {}", e, f.fingerprint);
        } else {
            println!("      fingerprint {}", f.fingerprint);
        }
    }
    // A finding is only worth reporting if the next step is clear.
    println!(
        "\nto stop reporting a fixture: add `path <glob>` or `stopword <word>` to .gesta/secret-allowlist"
    );
    println!(
        "a credential that is already committed has to be reverted and then rotated, in that order"
    );
    Ok(())
}

#[cfg(not(feature = "regex"))]
pub fn cmd_secret_scan(_history: bool, _json: bool) -> ZResult<()> {
    Err(crate::support::error::Error::new(
        crate::support::error::Code::Usage,
        "secret scanning needs the regex feature, which this build does not have",
    )
    .into())
}

/// Show what the server decided, newest last.
///
/// `--refused` answers the question a person asks after an incident: what was tried and turned away.
/// Without it the whole record is shown, which is what answers "was this token used".
pub fn cmd_audit(
    refused: bool,
    limit: Option<usize>,
    prune_before: Option<&str>,
    json_out: bool,
) -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    if let Some(when) = prune_before {
        let at = crate::transport::auth::parse_expiry(when).ok_or_else(|| {
            bad(format!(
                "--prune-before needs a unix timestamp or an ISO date, got {:?}",
                when
            ))
        })?;
        let cutoff = crate::support::clock::format_rfc3339(at);
        let removed = crate::support::audit::prune(&root, &cutoff)?;
        println!("pruned {} audit event(s) older than {}", removed, cutoff);
    }
    let rows = crate::support::audit::read(&root, refused, limit)?;
    if rows.is_empty() {
        println!(
            "no {} events recorded",
            if refused { "refused" } else { "audit" }
        );
        return Ok(());
    }
    if json_out {
        // One document holding an array, so a caller parses once rather than line by line.
        let items: Vec<crate::support::json::Json> = rows
            .iter()
            .map(|e| {
                crate::support::json::Json::obj(vec![
                    ("at", crate::support::json::Json::str(e.at.clone())),
                    ("who", crate::support::json::Json::str(e.who.clone())),
                    (
                        "decision",
                        crate::support::json::Json::str(e.decision.clone()),
                    ),
                    ("action", crate::support::json::Json::str(e.action.clone())),
                    ("target", crate::support::json::Json::str(e.target.clone())),
                    ("reason", crate::support::json::Json::str(e.reason.clone())),
                ])
            })
            .collect();
        let doc = crate::support::json::Json::obj(vec![
            ("schema", crate::support::json::Json::str("gesta@1")),
            ("count", crate::support::json::Json::int(rows.len() as i64)),
            ("events", crate::support::json::Json::Arr(items)),
        ]);
        // Routed through `emit` so `JSON_PRINTED` is set (#327). These emitters printed a document
        // carrying its schema and returned, which looks right and leaves the invariant broken: any
        // error path added after them would print a second object, and the caller would receive two
        // JSON documents on one stream. `emit` also stamps the schema, so the explicit one below stays
        // as documentation of the version rather than as the only place it comes from.
        crate::cli::jsonutil::emit(doc);
        return Ok(());
    }
    for e in &rows {
        if e.decision == "unreadable" {
            println!("  ?  unreadable line: {}", e.raw);
            continue;
        }
        let mark = if e.decision == "allowed" { "ok" } else { "!!" };
        println!(
            "  {} {} {} {} -> {} {}",
            mark, e.at, e.who, e.action, e.target, e.decision
        );
        if !e.reason.is_empty() {
            println!("      {}", e.reason);
        }
    }
    println!("\n{} event(s)", rows.len());
    Ok(())
}

/// `forge push`: set a branch on GitHub, GitLab or Gitea without the git binary.
///
/// This is the one operation that used to need git installed. Exporting to a bare directory and running
/// `git push` in it works and costs a process plus a full copy of the tree; this makes the three HTTP
/// requests a push is made of and sends the pack the server half already knows how to write.
///
/// The token comes from `--token` or `GESTA_FORGE_TOKEN`, never from the command line history by
/// default: a token in an argument is a token in the shell history and in `ps`.
pub fn cmd_forge_push(
    url: &str,
    branch: &str,
    remote_ref: &str,
    token: Option<&str>,
    user: &str,
    force: bool,
    json: bool,
) -> ZResult<()> {
    let push_root = crate::repo_root()?;
    repo::hooks::run(&push_root, "pre-push", &[url, branch])?;
    let (root, conn) = open_repo()?;

    // The url is checked before the token, because a caller who wrote a malformed url cannot get past
    // this point however good their token is. An ssh remote is a valid url for a push now: it needs
    // no token, because ssh does its own authentication, and the transport runs `git-receive-pack`
    // over the same child `forge pull` uses.
    let ssh = crate::transport::ssh::SshRemote::parse(url);
    if ssh.is_none() {
        crate::transport::http::proto::parse_http_url(url)?;
    }

    let tok = token
        .map(|t| t.to_string())
        .or_else(|| std::env::var("GESTA_FORGE_TOKEN").ok());
    if ssh.is_none() && tok.is_none() {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Usage,
            "no token: pass --token or set GESTA_FORGE_TOKEN. A public repository still needs one to \
             push, and reading it from the environment keeps it out of the shell history"
                .to_string(),
        )));
    }

    let mut ep = crate::transport::forge::Endpoint::new(url).with_user(user);
    if let Some(t) = tok {
        ep = ep.with_token(t);
    }

    let result =
        crate::transport::forge::push_branch(&conn, &root, &ep, branch, remote_ref, force)?;

    if json {
        crate::cli::jsonutil::emit(Json::obj(vec![
            ("ref", Json::str(result.name.clone())),
            ("ok", Json::Bool(result.ok)),
            ("message", Json::str(result.message.clone())),
        ]));
    } else {
        println!("pushed {} to {}", branch, url);
        println!("  {} now at the commit the remote accepted", remote_ref);
    }
    Ok(())
}

/// Fetch a branch over ssh, the way `git clone` does.
///
/// The protocol is the same one `pull_from_git` speaks: `git-upload-pack` writes an advertisement,
/// the client answers with `want` lines, and a pack comes back. The difference is the pipe: this runs
/// `ssh <host> git-upload-pack '<path>'` and talks down it, so the user's own ssh config and keys do
/// the authentication and this code never sees a credential.
///
/// `git-upload-pack` over ssh speaks protocol v0 by default (no `version=2` line, unlike the HTTP
/// route where a client can ask for v2 with a header), which is what `parse_refs` and `wants_body`
/// already handle.
fn pull_over_ssh(
    root: &std::path::Path,
    conn: &rusqlite::Connection,
    remote: &crate::transport::ssh::SshRemote,
    branch: &str,
    remote_name: &str,
    author: &str,
    json: bool,
) -> ZResult<()> {
    use crate::transport::gitclient as git;

    let mut session = crate::transport::ssh::SshSession::open(remote)?;
    let advert = session.read_advertisement()?;
    let refs = git::parse_refs(&advert)?;
    // The advertisement is read from this session, and this session is then spent: a
    // `git-upload-pack` child answers ONE request and exits, so a second `exchange` on the same pipe
    // fails with a broken pipe. Measured over the stand-in ssh on a repository with 25 tags: the first
    // pack arrived and the second request died. HTTP keeps the connection, ssh does not - each batch
    // needs its own child.
    drop(session);
    let (branch, head, sideband) = git::target(&refs, Some(branch)).map_err(|e| {
        crate::bad(format!(
            "{} does not advertise branch {}: {}",
            remote.destination(),
            branch,
            e
        ))
    })?;

    // Every tag commit, for the reason `pull_from_git` documents at length: a tag whose commit is an
    // ancestor of the head is not equal to it, so asking only for the head loses them.
    let all_tags = git::tags(&refs);
    let tags = all_tags.clone();
    let mut wants: Vec<String> = vec![head.clone()];
    for t in &all_tags {
        if !wants.contains(&t.commit) {
            wants.push(t.commit.clone());
        }
    }
    let mut caps = vec!["ofs-delta", "agent=gesta/0"];
    if refs.supports("side-band-64k") {
        caps.push("side-band-64k");
    }
    // One request per batch, several packs, one unpack (#0.2).
    //
    // A server that was handed 99 `want` lines in one conversation was measured dropping them
    // silently on jquery/jquery, so the refs have to arrive across several exchanges. Over ssh the
    // stream is a single child, so this is one `exchange` per batch down the same pipe.
    let batches = git::request_batches(&wants, git::WANTS_PER_REQUEST);
    let mut packs: Vec<Vec<u8>> = Vec::new();
    for (i, batch) in batches.iter().enumerate() {
        let request = git::wants_body(batch, &caps);
        // A fresh child per batch: upload-pack answers one request and exits, so the pipe from the
        // advertisement cannot be reused.
        let mut child_session = crate::transport::ssh::SshSession::open(remote)?;
        let child_advert = child_session.read_advertisement()?;
        // The advertisement has to be consumed before the request, or the parser would read it as
        // part of the pack response.
        let _ = git::parse_refs(&child_advert)?;
        let raw = child_session.exchange(&request).map_err(|e| {
            crate::bad(format!(
                "fetch {} of {} over ssh failed: {}",
                i + 1,
                batches.len(),
                e
            ))
        })?;
        packs.push(git::parse_pack_response(&raw, sideband)?);
    }

    // The remote writes git shas; gesta's names are changesets, so the pack becomes an import like
    // any other git repository.
    let scratch = std::env::temp_dir().join(format!("gesta-sshfetch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let done = (|| -> ZResult<()> {
        git::unpack_packs_into(&scratch, &packs).map_err(|e| crate::bad(format!("unpack: {e}")))?;
        git::write_ref(&scratch, &branch, &head).map_err(|e| crate::bad(format!("ref: {e}")))?;
        crate::cli::git_bridge::import(conn, &scratch, None)
            .map_err(|e| crate::bad(format!("import: {e}")))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    done?;

    let local_head: String = crate::store::resolve_rev(conn, &head)?.ok_or_else(|| {
        crate::bad(format!(
            "the pack was imported but no changeset claims git commit {head}, so the fetch cannot be merged"
        ))
    })?;

    let mut tagged = 0usize;
    for t in &tags {
        let Some(cs) = crate::store::resolve_rev(conn, &t.commit)? else {
            continue;
        };
        conn.execute(
            "INSERT INTO tags(name, changeset_id, message, created_at) VALUES(?1, ?2, NULL, ?3)
             ON CONFLICT(name) DO UPDATE SET changeset_id = excluded.changeset_id",
            rusqlite::params![t.name, cs, crate::now()],
        )?;
        tagged += 1;
    }

    // The tracking branch, so a second pull knows what it already has and `log forge/main` works.
    //
    // The row has to exist BEFORE anything reads it. `branch_head` refuses a name it does not know,
    // so asking for its current head first was itself the failure - and it arrived AFTER the import
    // had succeeded, which made a pull that worked report an error. Measured through the CLI over a
    // stand-in ssh: the changeset and the file arrived and the command still exited on "no such
    // branch: forge/master".
    let tracking = format!("{}/{}", remote_name, branch);
    let before: Option<String> = conn
        .query_row(
            "SELECT head FROM branches WHERE name = ?1",
            rusqlite::params![tracking],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, ?2, ?3)
         ON CONFLICT(name) DO NOTHING",
        rusqlite::params![tracking, crate::now(), branch],
    )?;
    crate::store::set_branch_head(conn, &tracking, &local_head)?;
    crate::store::refresh_branch_tree(conn, &tracking)?;
    let applied = if before.as_deref() == Some(local_head.as_str()) {
        0
    } else {
        1
    };

    let current = crate::store::current_branch(conn)?;
    if current == branch
        && crate::store::branch_head(conn, &current)?.as_deref() != Some(local_head.as_str())
    {
        crate::cli::cli_remote::merge_fetched(
            conn,
            root,
            remote_name,
            &branch,
            &local_head,
            author,
        )?;
    }
    crate::repo::materialise(conn, root, &current)?;
    if let Err(e) = crate::repo::rebuild_all_blame(conn) {
        eprintln!("blame rebuild after this transfer failed: {}", e);
    }
    crate::store::refresh_branch_tree(conn, &branch)?;
    crate::support::ops::record(conn, "pull", Some(&local_head), Some(remote_name))?;

    if json {
        crate::cli::jsonutil::emit(Json::obj(vec![
            ("remote", Json::str(remote_name.to_string())),
            ("branch", Json::str(branch.clone())),
            ("head", Json::str(local_head.clone())),
            ("applied", Json::Int(applied as i64)),
            ("tags", Json::Int(tagged as i64)),
            ("transport", Json::str("ssh")),
        ]));
    } else {
        println!(
            "pulled {} from {} ({}) into {} over ssh",
            branch,
            remote_name,
            remote.destination(),
            current
        );
        println!("  head is now {}", local_head);
        if tagged > 0 {
            println!(
                "  {} tag(s) recorded ({} of {} advertised)",
                tagged,
                tagged,
                tags.len()
            );
        }
    }
    Ok(())
}

/// Fetch a branch from a server that speaks this tool's bundle route.
///
/// The read half of `forge push`, against the same server. It deliberately does not pretend to be
/// general: git's `git-upload-pack` is a different protocol with a pack file on the wire, and a
/// command that accepted a GitHub URL and then failed inside a pack parser would be worse than one
/// that says which servers it can read.
pub fn cmd_forge_pull(
    url: &str,
    branch: &str,
    token: Option<&str>,
    remote_name: &str,
    author: &str,
    json: bool,
) -> ZResult<()> {
    // An ssh remote is a different transport, not a different URL of the same one: there is no HTTP
    // request to make and no token to send. It is checked FIRST, because `git@host:path` would
    // otherwise be handed to the HTTP client as a base url and fail somewhere inside a URL parser
    // with a message about nothing a person recognises.
    if let Some(remote) = crate::transport::ssh::SshRemote::parse(url) {
        let (root, conn) = open_repo()?;
        return pull_over_ssh(&root, &conn, &remote, branch, remote_name, author, json);
    }

    let (root, conn) = open_repo()?;
    let base = url.trim_end_matches('/');
    let tok = token
        .map(|t| t.to_string())
        .or_else(|| std::env::var("GESTA_FORGE_TOKEN").ok());

    // What this store already has, so the server sends only what is new. Empty for a first pull,
    // which is also how a clone of a bare forge would start.
    let have: Vec<String> = {
        let head = crate::store::branch_head(&conn, branch).unwrap_or(None);
        match head {
            Some(h) => crate::store::ancestors(&conn, &h).unwrap_or_default(),
            None => Vec::new(),
        }
    };
    let have: Vec<String> = have.into_iter().filter(|h| h != "none").collect();

    let target = crate::transport::http::bundle_url(base, branch, &have);
    let auth = tok.as_ref().map(|t| format!("x-access-token:{}", t));
    let (status, body) = crate::transport::http::request_with_auth(
        "GET",
        &target,
        None,
        auth.as_deref(),
        Some("application/octet-stream"),
    )?;
    if status == 401 || status == 403 {
        return Err(crate::bad(format!(
            "the server refused the token (HTTP {}): it has to allow reading this branch",
            status
        )));
    }
    if status == 404 {
        // Not one of ours. A gesta server answers `/v1/bundle`; github, gitlab and every other Git
        // host answer 404 there and speak `git-upload-pack` at the root. Fetching from those was the
        // difference between "replaces Git" and "replaces Git but only for repositories that already
        // run gesta", so the Git protocol is spoken instead of reporting the 404.
        return pull_from_git(base, branch, tok.as_deref(), remote_name, author);
    }
    if status != 200 {
        return Err(crate::bad(format!(
            "cannot fetch branch {} from {} ({}): {}",
            branch,
            base,
            status,
            String::from_utf8_lossy(&body).trim()
        )));
    }

    let bundle = crate::transport::remote::Bundle::decode(&body)?;
    let remote_head = bundle
        .head
        .clone()
        .ok_or_else(|| crate::bad(format!("the server returned no head for {}", branch)))?;
    // Objects first, branch second. Moving the local head here would discard local changesets the
    // merge below is meant to keep.
    let applied = crate::transport::remote::apply_bundle_opts(&conn, &bundle, false)?;
    let current = crate::store::current_branch(&conn)?;
    if current == branch
        && crate::store::branch_head(&conn, &current)?.as_deref() != Some(remote_head.as_str())
    {
        crate::cli::cli_remote::merge_fetched(
            &conn,
            &root,
            remote_name,
            branch,
            &remote_head,
            author,
        )?;
    }
    crate::repo::materialise(&conn, &root, &current)?;

    // The two derived tables a bundle does not carry. Skipping them left a pull answering "never
    // committed" for every arrived file and reporting the branch tree as stale.
    if let Err(e) = crate::repo::rebuild_all_blame(&conn) {
        eprintln!("blame rebuild after this transfer failed: {}", e);
    }
    crate::store::refresh_branch_tree(&conn, branch)?;
    crate::store::refresh_branch_tree(&conn, &format!("{}/{}", remote_name, branch))?;
    crate::support::ops::record(&conn, "pull", Some(&remote_head), Some(remote_name))?;

    if json {
        crate::cli::jsonutil::emit(Json::obj(vec![
            ("remote", Json::str(remote_name.to_string())),
            ("branch", Json::str(branch.to_string())),
            ("head", Json::str(remote_head.clone())),
            ("applied", Json::Int(applied as i64)),
        ]));
    } else {
        println!(
            "pulled {} changeset(s) from {} ({}) into {}",
            applied, remote_name, base, branch
        );
        println!("  head is now {}", remote_head);
    }
    Ok(())
}

/// Push every branch in one request.
///
/// The single-ref push exists and works; what it cannot do is move a `main` and a `release` without
/// two invocations and two packs, and without the second push re-sending objects the first already
/// delivered. This is the same request with several commands in it, which is what `git push --all`
/// sends.
pub fn cmd_forge_push_all(
    url: &str,
    token: Option<&str>,
    user: &str,
    force: bool,
    json: bool,
) -> ZResult<()> {
    let push_root = crate::repo_root()?;
    repo::hooks::run(&push_root, "pre-push", &[url, "*"])?;
    let (root, conn) = open_repo()?;

    let tok = token
        .map(|t| t.to_string())
        .or_else(|| std::env::var("GESTA_FORGE_TOKEN").ok());
    // An ssh remote authenticates through ssh and needs no token; an http one still does.
    let ssh = crate::transport::ssh::SshRemote::parse(url);
    if ssh.is_none() && tok.is_none() {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Usage,
            "no token: pass --token or set GESTA_FORGE_TOKEN. A public repository still needs one to \
             push, and reading it from the environment keeps it out of the shell history"
                .to_string(),
        )));
    }

    let mut ep = crate::transport::forge::Endpoint::new(url).with_user(user);
    if let Some(t) = tok {
        ep = ep.with_token(t);
    }

    let results = crate::transport::forge::push_all(&conn, &root, &ep, force)?;

    if json {
        crate::cli::jsonutil::emit(Json::arr(
            results
                .iter()
                .map(|r| {
                    Json::obj(vec![
                        ("ref", Json::str(r.name.clone())),
                        ("ok", Json::Bool(r.ok)),
                    ])
                })
                .collect(),
        ));
    } else if results.is_empty() {
        // Every branch is already at the id the remote holds. Saying nothing was pushed is honest and
        // different from failing; a caller that cannot tell the two apart will retry a no-op forever.
        println!("every branch is already at the commit {} holds", url);
    } else {
        println!(
            "pushed {} branch(es) to {} in one request",
            results.len(),
            url
        );
        for r in &results {
            println!("  {} now at the commit the remote accepted", r.name);
        }
    }
    Ok(())
}

/// Fetch one branch from a server that speaks Git rather than gesta.
///
/// The conversation is two requests: the advertisement for the refs and capabilities, then the pack
/// for the objects. From there it is the path a push already takes, in reverse: unpack into a scratch
/// repository and import it. Nothing here re-implements pack reading; `git unpack-objects` does that,
/// for the reason recorded beside the same call in `gitserver`.
fn pull_from_git(
    base: &str,
    branch: &str,
    token: Option<&str>,
    remote_name: &str,
    author: &str,
) -> ZResult<()> {
    use crate::transport::gitclient as git;

    let (root, conn) = open_repo()?;
    let auth = token.map(|t| format!("x-access-token:{}", t));
    let refs_url = format!(
        "{}/info/refs?service=git-upload-pack",
        base.trim_end_matches('/')
    );
    let (status, body) = crate::transport::http::request_with_auth(
        "GET",
        &refs_url,
        None,
        auth.as_deref(),
        Some(git::REFS_ACCEPT),
    )?;
    if status == 401 || status == 403 {
        return Err(crate::bad(format!(
            "the server refused the token (HTTP {status}): it has to allow reading this repository"
        )));
    }
    if status != 200 {
        return Err(crate::bad(format!(
            "cannot read the refs of {} ({}): {}",
            base,
            status,
            String::from_utf8_lossy(&body).trim()
        )));
    }
    let refs = git::parse_refs(&body)?;
    let (branch, head, sideband) = git::target(&refs, Some(branch))?;

    // Ask for the objects that make up `head` and nothing else. A `have` list would let the server
    // send only the difference, and this client has no way to say what it already holds in git's
    // terms: the objects it stores are named after gesta changesets, and a sha it could name is not
    // one of them. Sending the whole branch costs bandwidth on a second fetch and is correct; a
    // `have` list that named the wrong shas would produce a pack that cannot be unpacked.
    let mut caps = vec!["ofs-delta", "agent=gesta/0"];
    if refs.supports("side-band-64k") {
        caps.push("side-band-64k");
    }
    // The branch head and every tag commit, in one request.
    //
    // A tag on a commit the branch already reaches arrives with the branch; a tag on a commit no
    // fetched branch reaches does not, and a fetch that ignored them would import a history whose
    // release tags are missing. A second request would mean a second pack, and a pack has one header
    // and one trailer, so it could not be appended to the first.
    // Every tag commit is asked for, and the tag is recorded only if its commit arrived.
    //
    // The plain rule "ask for every tag" was kept after `--all-refs` was tried and withdrawn: a
    // variant that asked only for tags on the branch head itself recorded **0 of 166** on jquery,
    // because a tag whose commit is an ancestor of the head is not *equal* to it and the equality
    // check missed all of them. A variant that asked for the 99 tags on unmerged release branches in
    // one request got 67: the server does not honour that many `want` lines in one conversation.
    // Both were measured, both were worse than asking for everything, so this stays.
    let all_tags = git::tags(&refs);
    let tags = all_tags.clone();
    let mut wants: Vec<String> = vec![head.clone()];
    for t in &all_tags {
        if !wants.contains(&t.commit) {
            wants.push(t.commit.clone());
        }
    }
    // Several requests, one pack each, unpacked into one scratch.
    //
    // A single request asking for 99 tag commits was measured on jquery/jquery and the server dropped
    // them silently. A pack is self-contained, so N requests can be unpacked into the same object
    // store and imported once - which is the fix the roadmap recorded as the remaining work for 0.2.
    let batches = git::request_batches(&wants, git::WANTS_PER_REQUEST);
    let fetch_url = format!("{}/git-upload-pack", base.trim_end_matches('/'));
    let mut packs: Vec<Vec<u8>> = Vec::new();
    let mut pack_bytes = 0usize;
    for (i, batch) in batches.iter().enumerate() {
        let want = git::wants_body(batch, &caps);
        let (status, raw) = crate::transport::http::request_with_auth(
            "POST",
            &fetch_url,
            Some(&want),
            auth.as_deref(),
            Some(git::FETCH_CONTENT_TYPE),
        )?;
        if status != 200 {
            return Err(crate::bad(format!(
                "the server refused fetch {} of {} for {branch} ({}): {}",
                i + 1,
                batches.len(),
                status,
                String::from_utf8_lossy(&raw).trim()
            )));
        }
        let one = git::parse_pack_response(&raw, sideband)?;
        pack_bytes += one.len();
        packs.push(one);
    }
    crate::support::ops::record(
        &conn,
        "fetch",
        Some(&head),
        Some(&format!("{} request(s)", batches.len())),
    )?;

    let scratch = std::env::temp_dir().join(format!("gesta-gitfetch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let done = (|| -> ZResult<()> {
        git::unpack_packs_into(&scratch, &packs).map_err(|e| crate::bad(format!("unpack: {e}")))?;
        git::write_ref(&scratch, &branch, &head).map_err(|e| crate::bad(format!("ref: {e}")))?;
        crate::cli::git_bridge::import(&conn, &scratch, None)
            .map_err(|e| crate::bad(format!("import: {e}")))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    done?;

    // Translate the git sha into the changeset it became before merging.
    //
    // `import` records `git_commit` on every changeset it writes, so this is one indexed lookup. It
    // is not cosmetic: `merge_fetched` writes the head it is handed as the tracking branch's head and
    // then merges from that branch. Handed a git sha it wrote `7fd1a60b...` into `forge/master`, and a
    // merge from a head the store cannot resolve in its own names finds no ancestry to share with
    // `master` - so every pull fabricated an empty merge changeset. Three pulls of a repository that
    // had not moved produced three of them: 4 changesets became 6.
    let local_head: String = crate::store::resolve_rev(&conn, &head)?.ok_or_else(|| {
        crate::bad(format!(
            "the pack was imported but no changeset claims git commit {head}, so the fetch cannot be merged"
        ))
    })?;

    // Record the tags against the changesets their commits became. A tag whose commit did not come
    // back in the pack is skipped rather than invented: a tag pointing at nothing is worse than an
    // absent tag, because `show v1.0` would resolve to a changeset that does not exist.
    let mut tagged = 0usize;
    for t in &tags {
        let Some(cs) = crate::store::resolve_rev(&conn, &t.commit)? else {
            continue;
        };
        conn.execute(
            "INSERT INTO tags(name, changeset_id, message, created_at) VALUES(?1, ?2, NULL, ?3)
             ON CONFLICT(name) DO UPDATE SET changeset_id = excluded.changeset_id",
            rusqlite::params![t.name, cs, now()],
        )?;
        tagged += 1;
    }

    let current = crate::store::current_branch(&conn)?;
    if current == branch
        && crate::store::branch_head(&conn, &current)?.as_deref() != Some(local_head.as_str())
    {
        crate::cli::cli_remote::merge_fetched(
            &conn,
            &root,
            remote_name,
            &branch,
            &local_head,
            author,
        )
        .map_err(|e| crate::bad(format!("merge after fetch: {e}")))?;
    }
    crate::repo::materialise(&conn, &root, &current)
        .map_err(|e| crate::bad(format!("writing the working tree after the fetch: {e}")))?;

    // The same three steps `cmd_forge_pull` takes after a bundle, for the same reason: a fetched
    // commit with no blame rows answers "never committed" for every arrived file, and a branch tree
    // that was not refreshed reports the fetched files as stale.
    if let Err(e) = crate::repo::rebuild_all_blame(&conn) {
        eprintln!("blame rebuild after this fetch failed: {}", e);
    }
    crate::store::refresh_branch_tree(&conn, &branch)
        .map_err(|e| crate::bad(format!("refreshing the tree of {branch}: {e}")))?;
    // Only when the tracking branch exists. `merge_fetched` is what creates `<remote>/<branch>`, and
    // it does not run when the fetch already landed on the same head - the common second pull. Asking
    // for the tree of a branch that was never made aborted the whole pull with "no such branch:
    // forge/master" after the import had already succeeded, so the changesets arrived and the command
    // still reported failure.
    let tracking = format!("{}/{}", remote_name, branch);
    if crate::store::branch_head(&conn, &tracking).is_ok() {
        crate::store::refresh_branch_tree(&conn, &tracking)
            .map_err(|e| crate::bad(format!("refreshing the tree of {tracking}: {e}")))?;
    }
    crate::support::ops::record(&conn, "pull", Some(&local_head), Some(remote_name))?;
    // Say what was and was not carried, because a tag that is silent about being absent reads as a
    // tag that was lost. A tag whose commit is not an ancestor of the fetched branch does not travel
    // with it - that is the same rule `git clone --branch` follows - and on jquery/jquery 104 of 166
    // tags sit on release branches `main` never merged. Naming the count is the difference between
    // "this tool dropped my tags" and "these tags live on branches I did not fetch".
    println!(
        "fetched {} from {} ({} byte(s) in {} pack(s), {} of {} tag(s)) into {}",
        branch,
        base,
        pack_bytes,
        packs.len(),
        tagged,
        all_tags.len(),
        current
    );
    if tagged < all_tags.len() {
        println!(
            "  {} tag(s) point at commits outside this branch's history, so the server did not send \
             them: they live on release branches this branch never merged, and \
             `git clone --branch` leaves them out too",
            all_tags.len() - tagged
        );
    }
    println!("  head is now {} (git {})", local_head, head);
    Ok(())
}
