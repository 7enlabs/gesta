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
pub fn cmd_audit(refused: bool, limit: Option<usize>, json_out: bool) -> ZResult<()> {
    let (root, _conn) = open_repo()?;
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
    json: bool,
) -> ZResult<()> {
    let push_root = crate::repo_root()?;
    repo::hooks::run(&push_root, "pre-push", &[url, branch])?;
    let (root, conn) = open_repo()?;

    let tok = token
        .map(|t| t.to_string())
        .or_else(|| std::env::var("GESTA_FORGE_TOKEN").ok());
    if tok.is_none() {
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

    let result = crate::transport::forge::push_branch(&conn, &root, &ep, branch, remote_ref)?;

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
pub fn cmd_forge_push_all(url: &str, token: Option<&str>, user: &str, json: bool) -> ZResult<()> {
    let push_root = crate::repo_root()?;
    repo::hooks::run(&push_root, "pre-push", &[url, "*"])?;
    let (root, conn) = open_repo()?;

    let tok = token
        .map(|t| t.to_string())
        .or_else(|| std::env::var("GESTA_FORGE_TOKEN").ok());
    if tok.is_none() {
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

    let results = crate::transport::forge::push_all(&conn, &root, &ep)?;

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
