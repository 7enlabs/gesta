use super::handlers::{
    create_changeset_from_json, fetch_bundle_cached, fetch_bundle_stream, list_branches,
    receive_bundle, receive_bundle_stream, ChangeErr,
};
use super::*;

/// What a whole-repository read returns as its refusal, worded once.
const PATH_SCOPED_WHOLE_REPO_MESSAGE: &str = "this token is scoped to particular paths, and this \
endpoint serves a whole repository; use the per-file read endpoint, or ask for an unscoped token";

/// The audit detail when a path-scoped token asks for a whole-repository read, or `None` when the
/// token is allowed. Unscoped tokens and write tokens are allowed: an empty scope means "every path",
/// which is what an entry without a scope field grants.
fn whole_repo_read_denial(grant: Option<&crate::transport::auth::Grant>) -> Option<&'static str> {
    match grant {
        Some(g) if !g.scope.is_empty() => Some("path-scoped token asked for a whole repository"),
        _ => None,
    }
}

/// A small, read-only metrics document for a monitor or a dashboard.
///
/// Counts come from the same SQLite store and audit file the commands read, so there is no second
/// source of truth to drift. The endpoint is behind the same read token as every other `/v1/` route;
/// health stays open for liveness, metrics can name a branch and a head.
/// Prove the store can answer a read, without writing to it.
///
/// One row read from `meta` is the cheapest question that fails when the database is missing,
/// locked, or not a database. `open_db` runs `init_schema`, which migrates; a read-only probe is
/// the right shape here because a health check that can change the store is not a health check.
fn readiness(root: &Path) -> Result<(), String> {
    let conn = crate::store::open_db_read_only(root).map_err(|e| e.to_string())?;
    conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })
    .map_err(|e| format!("the store cannot answer a read: {e}"))?;
    Ok(())
}

fn metrics(root: &Path) -> Result<String, String> {
    let conn = crate::store::open_db(root).map_err(|e| e.to_string())?;
    crate::store::init_schema(&conn).map_err(|e| e.to_string())?;
    let branch = crate::store::current_branch(&conn).map_err(|e| e.to_string())?;
    let head = crate::store::branch_head(&conn, &branch).map_err(|e| e.to_string())?;
    let changesets: i64 = conn
        .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
        .unwrap_or(0);
    let objects: i64 = conn
        .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
        .unwrap_or(0);
    let audit = crate::support::audit::read(root, false, None).unwrap_or_default();
    let refused = audit
        .iter()
        .filter(|e| e.decision != "allowed" && e.decision != "unreadable")
        .count();
    let last = audit.last().map(|e| e.at.clone()).unwrap_or_default();
    let mut decisions = std::collections::BTreeMap::new();
    for entry in &audit {
        *decisions.entry(entry.decision.clone()).or_insert(0i64) += 1;
    }
    let decision_json = crate::support::json::Json::Obj(
        decisions
            .into_iter()
            .map(|(k, v)| (k, crate::support::json::Json::int(v)))
            .collect(),
    );
    Ok(crate::support::json::Json::obj(vec![
        ("branch", crate::support::json::Json::str(branch)),
        (
            "head",
            head.map(crate::support::json::Json::str)
                .unwrap_or(crate::support::json::Json::Null),
        ),
        ("changesets", crate::support::json::Json::int(changesets)),
        ("objects", crate::support::json::Json::int(objects)),
        (
            "audit_events",
            crate::support::json::Json::int(audit.len() as i64),
        ),
        (
            "audit_refused",
            crate::support::json::Json::int(refused as i64),
        ),
        ("audit_last", crate::support::json::Json::str(last)),
        // The ceiling answer has to be visible or it cannot be tuned. A refusal is a number here
        // rather than something only strace would show.
        (
            "refused_over_ceiling",
            crate::support::json::Json::int(crate::transport::http::refused_over_ceiling() as i64),
        ),
        (
            "busy_503",
            crate::support::json::Json::int(crate::transport::http::busy_503() as i64),
        ),
        (
            "max_connections",
            crate::support::json::Json::int(crate::transport::http::max_connections() as i64),
        ),
        ("audit_decisions", decision_json),
    ])
    .render())
}

/// Whether a request only reads, for `--read-only`.
///
/// A clone and a fetch are POSTs (`git-upload-pack`), so the route decides, not the method: every
/// POST is a write except the one that asks for objects.
pub(crate) fn is_read_only_request(method: &str, path: &str) -> bool {
    match method {
        "GET" | "HEAD" | "OPTIONS" => true,
        "POST" => path.ends_with("/git-upload-pack") || path == "/v1/objects",
        _ => false,
    }
}

fn read_audit_target(req: &Request, route: &str) -> String {
    let mut query = req.query.clone();
    let defaults: &[(&str, &str)] = match route {
        "/v1/log" => &[("limit", "20")],
        "/v1/blame" => &[("ignore_rev", "<repo-ignore-list>")],
        "/v1/tree" => &[("path", "<all>"), ("rev", "<current-branch>")],
        "/v1/file" => &[("rev", "<current-branch-and-pending>")],
        "/v1/grep" => &[
            ("files_with_matches", "false"),
            ("history", "false"),
            ("ignore_case", "false"),
            ("limit", "5000"),
            ("max_line", "0"),
            ("regex", "false"),
            ("word", "false"),
        ],
        "/v1/diff" => &[("name_only", "false")],
        _ => &[],
    };
    match route {
        "/v1/merge-base" => {
            if req.param("a").is_none() {
                query.push(("a".to_string(), "<missing>".to_string()));
            }
            if req.param("b").is_none() {
                query.push(("b".to_string(), "<missing>".to_string()));
            }
        }
        "/v1/diff"
            if !query
                .iter()
                .any(|(k, _)| ["changeset", "from", "to"].contains(&k.as_str())) =>
        {
            query.push(("from".to_string(), "<current-checkout-base>".to_string()));
            query.push(("to".to_string(), "<working-tree>".to_string()));
        }
        _ => {}
    }
    for (key, value) in defaults {
        if !query.iter().any(|(k, _)| k == key) {
            query.push(((*key).to_string(), (*value).to_string()));
        }
    }
    query.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let query = query
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                super::proto::url_encode(k),
                super::proto::url_encode(v)
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    if query.is_empty() {
        format!("{} {}", req.method, route)
    } else {
        format!("{} {}?{}", req.method, route, query)
    }
}

/// Limits one batch so a client cannot turn an object lookup into an unbounded response allocation.
const OBJECT_BATCH_MAX_IDS: usize = 128;
const OBJECT_BATCH_MAX_BYTES: u64 = 32 * 1024 * 1024;

fn fetch_objects_batch(root: &Path, body: &[u8], who: &str) -> Response {
    use crate::support::json::{self, Json};
    let text = match std::str::from_utf8(body) {
        Ok(s) => s,
        Err(_) => return Response::error(400, "Bad Request", "body must be UTF-8 JSON"),
    };
    let payload = match json::parse(text) {
        Ok(v) => v,
        Err(e) => return Response::error(400, "Bad Request", format!("bad JSON: {e}")),
    };
    let ids = match json::field(&payload, "ids") {
        Some(Json::Arr(ids)) if !ids.is_empty() && ids.len() <= OBJECT_BATCH_MAX_IDS => ids,
        Some(Json::Arr(_)) => {
            return Response::error(
                400,
                "Bad Request",
                format!("ids must contain 1..={OBJECT_BATCH_MAX_IDS} object IDs"),
            )
        }
        _ => return Response::error(400, "Bad Request", "ids must be an array of object IDs"),
    };
    let mut seen = HashSet::with_capacity(ids.len());
    let mut parsed = Vec::with_capacity(ids.len());
    let mut total = 0u64;
    for value in ids {
        let Some(id) = json::as_str(value) else {
            return Response::error(400, "Bad Request", "every object ID must be a string");
        };
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Response::error(400, "Bad Request", "an object ID is 64 hex characters");
        }
        if !seen.insert(id.to_ascii_lowercase()) {
            return Response::error(400, "Bad Request", format!("duplicate object ID {id}"));
        }
        parsed.push(id.to_string());
    }
    let conn = match crate::store::open_db(root) {
        Ok(c) => c,
        Err(_) => return Response::error(500, "Internal Server Error", "cannot open the store"),
    };
    let mut objects = Vec::with_capacity(parsed.len());
    let mut missing = Vec::new();
    for id in &parsed {
        let size = match crate::store::object_size(&conn, id) {
            Some(size) => size,
            None => {
                missing.push(Json::str(id.clone()));
                continue;
            }
        };
        total = match total.checked_add(size) {
            Some(n) if n <= OBJECT_BATCH_MAX_BYTES => n,
            _ => {
                return Response::error(
                    413,
                    "Payload Too Large",
                    format!(
                        "object batch exceeds {} MiB",
                        OBJECT_BATCH_MAX_BYTES / (1024 * 1024)
                    ),
                )
            }
        };
        let bytes = match crate::store::get_object_bytes(&conn, id) {
            Ok(bytes) => bytes,
            Err(_) => {
                missing.push(Json::str(id.clone()));
                continue;
            }
        };
        objects.push(Json::obj(vec![
            ("id", Json::str(id.clone())),
            (
                "content",
                Json::str(crate::transport::remote::enc_base64(&bytes)),
            ),
        ]));
    }
    log_access(
        root,
        who,
        "objects",
        "-",
        &format!(
            "{} IDs, {} bytes, {} missing",
            parsed.len(),
            total,
            missing.len()
        ),
    );
    Response::ok_json(Json::obj(vec![
        ("objects", Json::arr(objects)),
        ("missing", Json::arr(missing)),
    ]))
}

/// One structured allowed event per successful authenticated read, with canonical full request target.
pub fn route(
    root: &Path,
    req: &Request,
    auth: &Auth,
    forward: Option<&crate::support::audit_forward::Forwarder>,
) -> Response {
    route_with_scheme(root, req, auth, forward, "http")
}

pub(super) fn route_with_scheme(
    root: &Path,
    req: &Request,
    auth: &Auth,
    forward: Option<&crate::support::audit_forward::Forwarder>,
    scheme: &str,
) -> Response {
    let path = req.path.trim_end_matches('/');

    // A configured submodule proxy hands the git endpoints to the child repository, so a client
    // clone with --recurse-submodules gets child objects from this same server.
    let target = match crate::repo::submodule::resolve_proxied(root, path) {
        Ok(t) => t,
        Err(msg) => return Response::error(404, "Not Found", &msg),
    };
    let root = target.as_path();

    // A replica answers reads and refuses writes. There is no merge protocol behind two primaries,
    // so accepting a change here would diverge the store with nothing to reconcile it later.
    if crate::transport::http::read_only() && !is_read_only_request(&req.method, path) {
        return Response::error(
            403,
            "Forbidden",
            "this server is a read-only replica: send the write to the primary",
        );
    }

    // Health is open so a monitor can tell the process is alive without a
    // credential. Every other route needs one when the server has tokens.
    let needed = required_role(&req.method, path);

    let mut who = "anonymous".to_string();
    // A name for attribution, whether or not this route requires a credential. Locks are the reason:
    // the answer to "who is holding the 200 MB asset" is the whole point of a lock, and a server with
    // auth turned off still has to say something better than `anonymous` when a credential was sent.
    // The value is taken from the same header the auth path reads and is never used to grant access.
    if let Some(name) = req.authorization.as_deref().and_then(presented_name) {
        who = name;
    }
    let mut grant: Option<crate::transport::auth::Grant> = None;
    // Recorded once the decision is made. A request with no credential requirement is not an event
    // worth a line, but one that was authenticated is.
    let mut record_allowed = false;
    if let Some(needed) = needed {
        if auth.required {
            // Held in a local so the decoded token lives as long as this scope. The previous shape
            // ended the chain with `Box::leak(...)` to get a `&str` out of an owned `String`, which
            // leaked the credential into the process heap on every authenticated request: a
            // long-running server grew by one token per request, and the plaintext stayed readable
            // for the life of the process. A `String` binding has the same lifetime and no leak.
            let basic = req
                .authorization
                .as_deref()
                .and_then(|v| v.strip_prefix("Basic "))
                .and_then(decode_basic_token);
            let presented: Option<&str> = match req.authorization.as_deref() {
                Some(v) if v.starts_with("Bearer ") => v.strip_prefix("Bearer "),
                _ => basic.as_deref(),
            };
            let now = crate::support::clock::unix_now();
            match presented.map(|p| auth.authenticate_now(p, now)) {
                Some(crate::transport::auth::AuthOutcome::Granted(g))
                    if Auth::allows(g.role, needed) =>
                {
                    who = g.name.clone();
                    grant = Some(g);
                    record_allowed = true;
                }
                Some(crate::transport::auth::AuthOutcome::Expired(name)) => {
                    crate::support::audit::record_with(
                        root,
                        &crate::support::audit::Event {
                            who: &name,
                            decision: crate::support::audit::Decision::Expired,
                            action: req.method.as_str(),
                            target: path,
                            reason: "token expired",
                            remote: None,
                        },
                        forward,
                    );
                    return Response::error(
                        401,
                        "Unauthorized",
                        format!("token for {} expired", name),
                    );
                }
                Some(crate::transport::auth::AuthOutcome::Granted(g)) => {
                    // A real token asking for more than it has. The name is recorded because this is
                    // a misconfiguration worth finding, not an attack worth hiding.
                    crate::support::audit::record_with(
                        root,
                        &crate::support::audit::Event {
                            who: &g.name,
                            decision: crate::support::audit::Decision::WrongRole,
                            action: req.method.as_str(),
                            target: path,
                            reason: &format!("needs {:?}, token is {:?}", needed, g.role),
                            remote: None,
                        },
                        forward,
                    );
                    return Response::error(
                        403,
                        "Forbidden",
                        format!("token does not grant {:?} access", needed),
                    );
                }
                None | Some(crate::transport::auth::AuthOutcome::Unknown) => {
                    // A short sleep blunts online guessing without needing state
                    // per client. It costs an attacker 200 ms per attempt.
                    // Recorded before the sleep, so a flood of guesses leaves one line each rather
                    // than a file that grows only after the attacker gives up.
                    crate::support::audit::record_with(
                        root,
                        &crate::support::audit::Event {
                            who: "anonymous",
                            decision: crate::support::audit::Decision::NoToken,
                            action: req.method.as_str(),
                            target: path,
                            reason: "missing or invalid token",
                            remote: None,
                        },
                        forward,
                    );
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    return Response::error(
                        401,
                        "Unauthorized",
                        "missing or invalid token: send Authorization: Bearer <token>",
                    );
                }
            }
        }
    }

    // Written after the auth decision and before the work, so a request that is about to run appears
    // in the record even if it then fails part way.
    if record_allowed && !(req.method == "GET" && needed == Some(Role::Read)) {
        crate::support::audit::record_with(
            root,
            &crate::support::audit::Event {
                who: &who,
                decision: crate::support::audit::Decision::Allowed,
                action: req.method.as_str(),
                target: path,
                reason: "",
                remote: None,
            },
            forward,
        );
    }

    let response = match (req.method.as_str(), path) {
        // Two questions, and they are not the same one.
        //
        // `/v1/health` is liveness: is this process up and answering HTTP. It must not touch the
        // store, because a probe that fails when the repository is briefly locked would restart a
        // server that is working; `health_needs_no_repository` pins that on purpose.
        //
        // `/v1/ready` is readiness: can this process serve a request from its store. A repository
        // whose database was removed answered `/v1/health` exactly like a healthy one, which is
        // correct for liveness and useless as a readiness signal, so the second question got its
        // own route rather than changing the first one's meaning under an existing caller.
        ("GET", "/v1/health") => Response::ok_text("ok"),
        ("GET", "/v1/ready") => match readiness(root) {
            Ok(()) => Response::ok_text("ready"),
            Err(e) => Response::error(503, "Service Unavailable", e),
        },
        ("GET", "/v1/metrics") => match metrics(root) {
            Ok(s) => Response::ok_text(s),
            Err(e) => Response::error(500, "Internal Server Error", e),
        },
        ("GET", "/v1/branches") => match list_branches(root) {
            Ok(s) => Response::ok_text(s),
            Err(e) => Response::error(
                status_of(e.as_ref()).0,
                status_of(e.as_ref()).1,
                e.to_string(),
            ),
        },
        // Two read routes hand back a whole repository - the branch bundle and the git smart-HTTP
        // advertisement - and neither can be filtered by path: a bundle's identity is its history, and
        // upload-pack's is its refs. The documented model says reading is covered by the path scope
        // (#437) and only the per-file route actually checked it, so a token scoped to one directory
        // could fetch everything through either of these.
        //
        // The honest answer for a scoped token is a refusal that says why. Silently serving the whole
        // tree is the bug; silently serving nothing would leave the token unable to do its stated job
        // with no explanation.
        ("GET", "/v1/bundle") => {
            // A path-scoped read token may not take the whole tree (#437).
            //
            // The documented model says "reading is already covered by the path scope", and only
            // `read_file_at` actually checked it: this route hands back the whole chain and every
            // object of a branch, which for a token scoped to one directory is the rest of the
            // repository. There is no way to serve a partial bundle - the format is a branch's
            // history, and a filtered one would be a different object with different hashes - so the
            // honest answer is to refuse and say why, rather than to quietly ignore the scope.
            //
            // A token with no scope, or a write token, is unaffected: `scope.is_empty()` is the
            // unscoped case and `Role::Write` already implies the whole tree.
            if let Some(denial) = whole_repo_read_denial(grant.as_ref()) {
                log_access(root, &who, "bundle", "refused", denial);
                // The token check already recorded "allowed" for this request, because the token is
                // real. Without this line `token audit` shows the request as allowed while the reply
                // was 403, which is the one thing an audit log must never do:
                //
                //     HTTP 403 Forbidden "this token is scoped to particular paths"
                //     token audit:  scoped  allowed  /v1/bundle  (no reason)
                crate::support::audit::record_with(
                    root,
                    &crate::support::audit::Event {
                        who: &who,
                        decision: crate::support::audit::Decision::PathRefused,
                        action: req.method.as_str(),
                        target: path,
                        reason: denial,
                        remote: None,
                    },
                    forward,
                );
                return Response::error(403, "Forbidden", PATH_SCOPED_WHOLE_REPO_MESSAGE);
            }
            let branch = req.param("branch").unwrap_or("main");
            let have: HashSet<String> = req
                .param("have")
                .map(|h| {
                    h.split(',')
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default();
            // `depth=0` means the head alone, and a missing parameter means everything. Both have to
            // be told apart from `depth=0` being falsy.
            let depth = req
                .param("depth")
                .and_then(|d| d.trim().parse::<usize>().ok());
            let patterns: Vec<String> = req
                .param("path")
                .map(|p| {
                    p.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            match fetch_bundle_cached(root, branch, &have, depth, &patterns) {
                Ok(Some(bytes)) => {
                    log_access(
                        root,
                        &who,
                        "bundle",
                        branch,
                        &format!("{} bytes", bytes.len()),
                    );
                    Response::ok_binary(bytes)
                }
                Ok(None) => Response::error(404, "Not Found", format!("no branch {}", branch)),
                Err(e) => Response::error(
                    status_of(e.as_ref()).0,
                    status_of(e.as_ref()).1,
                    e.to_string(),
                ),
            }
        }
        // Streaming bundle endpoint for large repositories
        // Uses chunked transfer encoding to stream the bundle without buffering in memory
        ("GET", "/v1/bundle/stream") => {
            // Same access control as regular bundle
            if let Some(denial) = whole_repo_read_denial(grant.as_ref()) {
                log_access(root, &who, "bundle", "refused", denial);
                crate::support::audit::record_with(
                    root,
                    &crate::support::audit::Event {
                        who: &who,
                        decision: crate::support::audit::Decision::PathRefused,
                        action: req.method.as_str(),
                        target: path,
                        reason: denial,
                        remote: None,
                    },
                    forward,
                );
                return Response::error(403, "Forbidden", PATH_SCOPED_WHOLE_REPO_MESSAGE);
            }
            let branch: String = req.param("branch").unwrap_or("main").to_string();
            let have: HashSet<String> = req
                .param("have")
                .map(|h| {
                    h.split(',')
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default();
            let depth = req
                .param("depth")
                .and_then(|d| d.trim().parse::<usize>().ok());
            let patterns: Vec<String> = req
                .param("path")
                .map(|p| {
                    p.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let offset = req
                .param("offset")
                .and_then(|d| d.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let limit = req
                .param("limit")
                .and_then(|d| d.trim().parse::<u64>().ok());

            // Check branch exists before streaming (same as regular bundle)
            let conn = match open_db(root) {
                Ok(c) => c,
                Err(e) => {
                    return Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    )
                }
            };
            if let Err(e) = init_schema(&conn) {
                return Response::error(
                    status_of(e.as_ref()).0,
                    status_of(e.as_ref()).1,
                    e.to_string(),
                );
            }
            if branch_head(&conn, &branch).is_err() {
                return Response::error(404, "Not Found", format!("no branch {}", branch));
            }

            // Stream the bundle using chunked transfer encoding
            let root_owned = root.to_path_buf();
            Response::ok_binary_streaming(move |writer| {
                fetch_bundle_stream(
                    &root_owned,
                    &branch,
                    &have,
                    depth,
                    &patterns,
                    offset,
                    limit,
                    writer,
                )
                .map(|_| ())
                .map_err(|e| std::io::Error::other(e.to_string()))
            })
        }
        // ---- git-lfs ----
        //
        // The batch call is how a client learns where to fetch a large object, and the object route is
        // what it fetches. Both sit under the same prefix so one auth decision covers them: a client
        // that may read the repository may read the objects its trees point at.
        //
        // The `href` is a path, not an absolute URL. `Request` carries no host and no scheme, and
        // inventing one from the path would produce a link that is wrong behind any proxy. A client
        // resolves a relative href against the endpoint it called, which is the correct answer by
        // construction.
        // ---- git-lfs locks ----
        //
        // The three calls git-lfs makes to hold a path: list, claim, release. They sit under the same
        // prefix as the objects so one auth decision covers the repository, and each one writes an
        // access row, because "who took the lock on the 200 MB asset" is the question these exist to
        // answer afterwards.
        ("GET", p) if p.ends_with("/info/lfs/locks") => {
            let conn = match open_db(root) {
                Ok(c) => c,
                Err(e) => {
                    return Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    )
                }
            };
            // `path` and `id` are the two filters the spec defines for this call, and they are
            // different columns. Passing the path filter as an owner is how this returned every lock
            // while reporting success; the filters stay separate here.
            //
            // `req.query` is the parsed query string, and it is the only place these filters exist:
            // `p` is the path with the query already trimmed, so reading `?path=` off it yields `None`
            // and the list comes back unfiltered while the response says 200. That is the third time
            // this endpoint produced a filter that silently did nothing.
            let param = |k: &str| -> Option<String> {
                req.query
                    .iter()
                    .find(|(name, _)| name == k)
                    .map(|(_, v)| v.clone())
            };
            let want_path = param("path");
            let want_id = param("id");
            let locks =
                crate::transport::lfs::list(&conn, None, want_path.as_deref(), want_id.as_deref());
            log_access(
                root,
                &who,
                "git-lfs-locks",
                p,
                &format!("{} listed", locks.len()),
            );
            let body = crate::transport::lfs::locks_json(&locks);
            Response::ok_with_type(body.into_bytes(), "application/vnd.git-lfs+json")
        }
        ("POST", p) if p.ends_with("/info/lfs/locks") => {
            let conn = match open_db(root) {
                Ok(c) => c,
                Err(e) => {
                    return Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    )
                }
            };
            let (path, refname) = match crate::transport::lfs::parse_lock_request(&req.body) {
                Some(v) => v,
                None => {
                    return Response::error(
                        422,
                        "Unprocessable Entity",
                        "a lock body must name a path".to_string(),
                    )
                }
            };
            let at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            match crate::transport::lfs::lock_audited(&conn, &path, &who, refname.as_deref(), at) {
                Ok(outcome) => {
                    // A lock that disappears because its holder never came back is a decision the
                    // server made, not an accident of the clock. The holder is gone, so this line
                    // is the only account of why the path changed hands.
                    if let Some(dead) = &outcome.reclaimed {
                        crate::support::audit::record_with(
                            root,
                            &crate::support::audit::Event {
                                who: &who,
                                decision: crate::support::audit::Decision::Allowed,
                                action: "git-lfs-reclaim",
                                target: &path,
                                reason: &format!(
                                    "lease expired: previous holder {} locked at {}",
                                    dead.owner, dead.locked_at
                                ),
                                remote: None,
                            },
                            forward,
                        );
                    }
                    let l = outcome.lock;
                    log_access(root, &who, "git-lfs-lock", &path, "taken");
                    let body = format!("{{\"lock\":{}}}", crate::transport::lfs::one_json(&l));
                    Response::ok_with_type(body.into_bytes(), "application/vnd.git-lfs+json")
                }
                Err(msg) => {
                    // 409 with the holder named, which is what git-lfs reads to show the user who to
                    // ask. A plain 403 would lose that.
                    let holder = crate::transport::lfs::list(&conn, None, Some(&path), None)
                        .into_iter()
                        .find(|l| l.path == path);
                    let body = match holder {
                        Some(l) => format!(
                            "{{\"lock\":{},\"message\":{}}}",
                            crate::transport::lfs::one_json(&l),
                            crate::transport::lfs::quote(&msg)
                        ),
                        None => format!("{{\"message\":{}}}", crate::transport::lfs::quote(&msg)),
                    };
                    log_access(root, &who, "git-lfs-lock", &path, "refused");
                    Response::error_with_type(409, "Conflict", body.into_bytes())
                }
            }
        }
        ("POST", p) if p.ends_with("/info/lfs/locks/verify") => {
            let conn = match open_db(root) {
                Ok(c) => c,
                Err(e) => {
                    return Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    )
                }
            };
            // `verify` answers "which of these paths can I lock", and git-lfs calls it before a push
            // so it can refuse early. Our answer is the locks that exist, split the same way the spec
            // splits them: ours, and theirs.
            let locks = crate::transport::lfs::list(&conn, None, None, None);
            let (mine, theirs): (Vec<_>, Vec<_>) = locks.into_iter().partition(|l| l.owner == who);
            let body = crate::transport::lfs::verify_json(&mine, &theirs);
            Response::ok_with_type(body.into_bytes(), "application/vnd.git-lfs+json")
        }
        ("POST", p) if p.ends_with("/info/lfs/locks/unlock") || p.contains("/locks/unlock") => {
            let conn = match open_db(root) {
                Ok(c) => c,
                Err(e) => {
                    return Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    )
                }
            };
            let (id, force) = match crate::transport::lfs::parse_unlock(&req.body) {
                Some(v) => v,
                None => {
                    return Response::error(
                        422,
                        "Unprocessable Entity",
                        "an unlock body must name a lock id".to_string(),
                    )
                }
            };
            // `force` releases a lock held by somebody else, so it is a privilege and not a
            // preference: the caller may only assert it when the server actually knows who they are
            // (#153). Before this, `force` came straight out of the request body, so any caller could
            // release any lock - and on a server with auth off the holder name is self-asserted too,
            // which made every lock releasable by anyone.
            //
            // When `grant` is `None` the request was not authenticated at all: either the route does
            // not require it (auth off) or the token was absent, and `who` is then whatever the
            // client typed. Neither is an identity. Keep the ordinary path - an owner releasing their
            // own lock - and refuse the privileged one.
            // `force` releases a lock somebody else holds, so the question is who is asking (#153).
            //
            // Two cases, and the first version of this fix got them backwards. On a server with
            // tokens configured, `force` needs a credential that the server verified: without one,
            // `who` is a name the client typed and the audit line would name the victim. On a server
            // with auth off there is nothing to verify against, and `force` is how the single-user
            // workflow releases a stale lock - refusing it there breaks the feature to protect
            // nobody. `bench/lfs_locks.py` covers that second case and went red when I got this
            // wrong, which is the value of having the bench.
            let force = if auth.required {
                match grant.as_ref() {
                    None => {
                        return Response::error(
                            403,
                            "Forbidden",
                            "this server requires a token to release another client's lock"
                                .to_string(),
                        )
                    }
                    Some(g) if g.role == crate::transport::auth::Role::Read => {
                        return Response::error(
                            403,
                            "Forbidden",
                            "releasing another client's lock needs a write token".to_string(),
                        )
                    }
                    Some(_) => force,
                }
            } else {
                force
            };
            match crate::transport::lfs::unlock(&conn, &id, &who, force) {
                Ok(l) => {
                    log_access(root, &who, "git-lfs-unlock", &l.path, "released");
                    let body = format!("{{\"lock\":{}}}", crate::transport::lfs::one_json(&l));
                    Response::ok_with_type(body.into_bytes(), "application/vnd.git-lfs+json")
                }
                Err(msg) => Response::error(403, "Forbidden", msg),
            }
        }
        ("POST", p) if p.ends_with("/info/lfs/objects/batch") => {
            let (op, wanted) = match crate::transport::lfs::parse_batch(&req.body) {
                Ok(v) => v,
                Err(msg) => return Response::error(422, "Unprocessable Entity", msg.to_string()),
            };
            if op != "download" && op != "upload" {
                return Response::error(
                    422,
                    "Unprocessable Entity",
                    format!("this server does not serve the {op} operation"),
                );
            }
            // The answer comes from the store, never from what the request claimed. An oid the store
            // does not hold is reported as missing inside the batch, so a client learns the object is
            // gone instead of retrying a link that never worked.
            let conn = match crate::store::open_db(root) {
                Ok(c) => c,
                Err(_) => {
                    return Response::error(
                        500,
                        "Internal Server Error",
                        "cannot open the store".to_string(),
                    )
                }
            };
            let mut results = Vec::new();
            let mut present = 0usize;
            let mut held = 0usize;
            for obj in &wanted {
                // An upload asks "do you need these bytes?" and the answer for an object the store
                // already holds is "no", with no actions block. That is a different answer from
                // Missing: a client that reads Missing for an upload retries forever, while
                // AlreadyThere tells it the transfer is done. Presence is read from the row, so an
                // inline or chunked object counts too, not only a sidecar file.
                let found = match crate::store::object_size(&conn, &obj.oid) {
                    Some(size) => {
                        present += 1;
                        if op == "upload" {
                            held += 1;
                            crate::transport::lfs::Found::AlreadyThere
                        } else {
                            crate::transport::lfs::Found::Present { size }
                        }
                    }
                    None if op == "upload" => crate::transport::lfs::Found::NeedsUpload,
                    None => crate::transport::lfs::Found::Missing,
                };
                results.push((obj.clone(), found));
            }
            let prefix = lfs_prefix(p);
            let body = crate::transport::lfs::batch_response(
                &results,
                |oid| lfs_object_href(req, &prefix, oid, scheme),
                "2099-01-01T00:00:00Z",
            );
            log_access(
                root,
                &who,
                "git-lfs-batch",
                p,
                &format!(
                    "{} asked, {present} present, {held} already held",
                    results.len()
                ),
            );
            Response::ok_with_type(body.into_bytes(), "application/vnd.git-lfs+json")
        }
        // An upload the batch said the server wants. The bytes are named by their hash, so the
        // server checks that the body it received hashes to the oid it was told: a mismatch is the
        // client's error, and storing it under the claimed name would corrupt every later read.
        ("PUT", p) if p.contains("/info/lfs/objects/") => {
            let oid = p
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("");
            if oid.len() != 64 || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
                return Response::error(
                    400,
                    "Bad Request",
                    "an oid is 64 hex characters".to_string(),
                );
            }
            if crate::store::hash_bytes(&req.body) != oid {
                return Response::error(
                    422,
                    "Unprocessable Entity",
                    "the uploaded bytes do not hash to the oid".to_string(),
                );
            }
            let conn = match crate::store::open_db(root) {
                Ok(c) => c,
                Err(_) => {
                    return Response::error(
                        500,
                        "Internal Server Error",
                        "cannot open the store".to_string(),
                    )
                }
            };
            match crate::store::put_object_bytes(&conn, &req.body) {
                Ok(_) => {
                    log_access(
                        root,
                        &who,
                        "git-lfs-upload",
                        p,
                        &format!("{} bytes", req.body.len()),
                    );
                    Response::ok_text("stored".to_string())
                }
                Err(e) => Response::error(400, "Bad Request", e.to_string()),
            }
        }
        ("GET", p) if p.contains("/info/lfs/objects/") => {
            let oid = p
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("");
            if oid.len() != 64 || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
                return Response::error(
                    400,
                    "Bad Request",
                    "an oid is 64 hex characters".to_string(),
                );
            }
            let conn = match crate::store::open_db(root) {
                Ok(c) => c,
                Err(_) => {
                    return Response::error(
                        500,
                        "Internal Server Error",
                        "cannot open the store".to_string(),
                    )
                }
            };
            match crate::store::get_object_bytes(&conn, oid) {
                Ok(bytes) => {
                    log_access(
                        root,
                        &who,
                        "git-lfs-object",
                        p,
                        &format!("{} bytes", bytes.len()),
                    );
                    Response::ok_with_type(bytes, "application/octet-stream")
                }
                Err(_) => Response::error(404, "Not Found", format!("no object {oid}")),
            }
        }
        // ---- git smart HTTP ----
        //
        // `git clone http://host/git/repo` asks for `info/refs?service=git-upload-pack` first, and
        // then POSTs to `git-upload-pack`. Two requests, and a repository that answers the first and
        // not the second makes the client fail after it has already printed progress.
        // One block for both services. Two blocks where the first matched every `/info/refs` made the
        // second unreachable, and a push then read an upload-pack advertisement and failed with a
        // message about a service the server never got a chance to serve.
        ("GET", p) if p.contains("/info/refs") => {
            let service = req.param("service").unwrap_or("");
            match service {
                "git-upload-pack" => {
                    // Same refusal as the bundle route (#437): upload-pack serves a whole repository,
                    // so a token scoped to particular paths cannot be honoured here either. Refusing
                    // beats ignoring the scope.
                    if let Some(denial) = whole_repo_read_denial(grant.as_ref()) {
                        log_access(root, &who, "git-info-refs", p, denial);
                        crate::support::audit::record_with(
                            root,
                            &crate::support::audit::Event {
                                who: &who,
                                decision: crate::support::audit::Decision::PathRefused,
                                action: req.method.as_str(),
                                target: p,
                                reason: denial,
                                remote: None,
                            },
                            forward,
                        );
                        return Response::error(403, "Forbidden", PATH_SCOPED_WHOLE_REPO_MESSAGE);
                    }
                    // A v2 client says so on every request, including this one. Answering with the v0
                    // ref list would leave it parsing refs as capabilities and failing with a protocol
                    // error that names nothing useful.
                    if crate::transport::protocol_v2::wants_v2(req.git_protocol.as_deref()) {
                        // The advertisement reports the store's object format; served objects are
                        // real git objects in that format, so a sha256 store must say sha256.
                        let format = crate::store::open_db(root)
                            .and_then(|c| crate::store::hash_kind(&c))
                            .unwrap_or(crate::store::gitobj::HashKind::Sha1);
                        let bytes = crate::transport::protocol_v2::capability_advertisement_with(
                            env!("CARGO_PKG_VERSION"),
                            format,
                        );
                        log_access(
                            root,
                            &who,
                            "git-upload-pack-advert-v2",
                            p,
                            &format!("{} bytes", bytes.len()),
                        );
                        return Response::ok_with_type(
                            bytes,
                            "application/x-git-upload-pack-advertisement",
                        );
                    }
                    match crate::transport::gitserver::advertise(root) {
                        Ok(body) => {
                            log_access(
                                root,
                                &who,
                                "git-info-refs",
                                p,
                                &format!("{} bytes", body.len()),
                            );
                            Response::ok_with_type(
                                body,
                                "application/x-git-upload-pack-advertisement",
                            )
                        }
                        Err(e) => Response::error(
                            status_of(e.as_ref()).0,
                            status_of(e.as_ref()).1,
                            e.to_string(),
                        ),
                    }
                }
                "git-receive-pack" => match crate::transport::gitserver::advertise_receive(root) {
                    Ok(bytes) => {
                        log_access(
                            root,
                            &who,
                            "git-receive-pack-advert",
                            p,
                            &format!("{} bytes", bytes.len()),
                        );
                        Response::ok_with_type(
                            bytes,
                            "application/x-git-receive-pack-advertisement",
                        )
                    }
                    Err(e) => Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    ),
                },
                other => Response::error(
                    403,
                    "Forbidden",
                    format!(
                        "service {} is not served here (git-upload-pack and git-receive-pack are)",
                        other
                    ),
                ),
            }
        }
        ("POST", p) if p.ends_with("/git-receive-pack") => {
            // The grant when the server has one. A server with no tokens has already decided the
            // request is allowed; a server with tokens refused an unknown one above.
            let check = grant.as_ref().map(|g| {
                let g = g.clone();
                move |branch: &str| g.permits_branch(branch)
            });
            let allowed: Option<&dyn Fn(&str) -> bool> =
                check.as_ref().map(|f| f as &dyn Fn(&str) -> bool);
            // The role and the branch scope are the two checks this route used to make. The path
            // scope is the third, passed through because only `receive_pack` knows which files the
            // pushed commits touch, and it can only answer that after the import.
            match crate::transport::gitserver::receive_pack_scoped(
                root,
                &req.body,
                allowed,
                grant.as_ref(),
                &who,
            ) {
                Ok(bytes) => {
                    log_access(
                        root,
                        &who,
                        "git-receive-pack",
                        p,
                        &format!("{} bytes", bytes.len()),
                    );
                    Response::ok_with_type(bytes, "application/x-git-receive-pack-result")
                }
                // A pack that could not be unpacked is the client's bytes, not our failure. The
                // message also goes to stderr: git prints only the status code, so a reason that
                // lives only in the body is a reason nobody reads.
                Err(e) => {
                    eprintln!("receive-pack refused: {}", e);
                    Response::error(400, "Bad Request", e.to_string())
                }
            }
        }
        ("POST", p) if p.ends_with("/git-upload-pack") => {
            // A v2 request names its command in the first section. The v0 path reads `want` lines
            // directly, and handing it a v2 body finds no wants and answers an empty pack, which
            // looks like a repository with no objects rather than a protocol mismatch.
            if crate::transport::protocol_v2::wants_v2(req.git_protocol.as_deref()) {
                let command = crate::transport::protocol_v2::command_of(&req.body);
                if command.as_deref() == Some("ls-refs") {
                    let served = match crate::transport::http::open_repo_for_serve(root) {
                        Ok(s) => s,
                        Err(e) => {
                            return Response::error(
                                status_of(e.as_ref()).0,
                                status_of(e.as_ref()).1,
                                e.to_string(),
                            )
                        }
                    };
                    let head = if served.refs.iter().any(|(n, _)| n == "main") {
                        Some("main")
                    } else {
                        served.refs.first().map(|(n, _)| n.as_str())
                    };
                    match crate::transport::protocol_v2::ls_refs(&req.body, &served.refs, head) {
                        Ok(bytes) => {
                            log_access(
                                root,
                                &who,
                                "git-v2-ls-refs",
                                p,
                                &format!("{} bytes", bytes.len()),
                            );
                            Response::ok_with_type(bytes, "application/x-git-upload-pack-result")
                        }
                        Err(e) => Response::error(
                            status_of(e.as_ref()).0,
                            status_of(e.as_ref()).1,
                            e.to_string(),
                        ),
                    }
                } else if command.as_deref() == Some("fetch") {
                    // The v2 arguments are read here and handed to the same code that answers v0. A
                    // second implementation of reachability would be a second thing to keep in step,
                    // and the difference between the two requests is the framing, not the answer.
                    let (wants, haves, done) =
                        crate::transport::protocol_v2::parse_fetch(&req.body);

                    // A `deepen` request is answered by a cut pack and a `shallow-info` section.
                    // The ordinary path below sends everything the wants reach, which is the one
                    // answer a shallow client must not receive.
                    let (deepen, client_shallow, unsupported) =
                        crate::transport::protocol_v2::parse_shallow_request(&req.body);
                    if let Some(name) = unsupported {
                        return Response::error(
                            400,
                            "Bad Request",
                            format!("{name} is not supported by this server"),
                        );
                    }
                    let (filter, bad_filter) =
                        crate::transport::protocol_v2::parse_filter(&req.body);
                    if let Some(spec) = bad_filter {
                        return Response::error(
                            400,
                            "Bad Request",
                            format!("filter {spec} is not supported by this server"),
                        );
                    }

                    // A fetch that named haves and did not say `done` is a negotiation round: the
                    // client asks whether anything is shared and expects `acknowledgments`. When the
                    // server answers `ready`, a v2 client expects the pack in the same response, so
                    // a shallow negotiation appends `shallow-info` and the cut pack here.
                    if !haves.is_empty() && !done {
                        let known: Vec<String> =
                            match crate::transport::http::open_repo_for_serve(root) {
                                Ok(served) => {
                                    let server_shas: Vec<String> =
                                        served.refs.iter().map(|(_, sha)| sha.clone()).collect();
                                    // A have counts as shared when the server holds a commit with that
                                    // id; the export names every object, but only refs are checked here
                                    // because a full reachability walk per round is what v2 exists to
                                    // avoid repeating.
                                    haves
                                        .iter()
                                        .filter(|h| server_shas.iter().any(|s| s == *h))
                                        .cloned()
                                        .collect()
                                }
                                Err(_) => Vec::new(),
                            };
                        if crate::transport::protocol_v2::parse_wait_for_done(&req.body) {
                            let bytes = crate::transport::protocol_v2::acknowledgments_waiting(
                                &haves, &known,
                            );
                            log_access(
                                root,
                                &who,
                                "git-v2-ack",
                                p,
                                &format!(
                                    "{} have(s), {} shared, waiting for done",
                                    haves.len(),
                                    known.len()
                                ),
                            );
                            return Response::ok_with_type(
                                bytes,
                                "application/x-git-upload-pack-result",
                            );
                        }
                        let mut bytes = if deepen.is_some() && !known.is_empty() {
                            crate::transport::protocol_v2::acknowledgments_followed(&haves, &known)
                        } else {
                            crate::transport::protocol_v2::acknowledgments(&haves, &known)
                        };
                        if let Some(depth) = deepen {
                            if !known.is_empty() {
                                match crate::transport::http::open_repo_for_serve(root) {
                                    Ok(served) => {
                                        match crate::transport::gitserver::shallow_pack_with_filter_hash(
                                            served.objects,
                                            &wants,
                                            &haves,
                                            depth,
                                            &client_shallow,
                                            filter.as_ref(),
                                            served.hash,
                                        ) {
                                            Ok(plan) => {
                                                bytes.extend(
                                                    crate::transport::protocol_v2::shallow_info(
                                                        &plan.shallow,
                                                        &plan.unshallow,
                                                    ),
                                                );
                                                bytes.extend(
                                                    crate::transport::protocol_v2::fetch_response(
                                                        &plan.pack,
                                                    ),
                                                );
                                            }
                                            Err(e) => {
                                                return Response::error(
                                                    status_of(e.as_ref()).0,
                                                    status_of(e.as_ref()).1,
                                                    e.to_string(),
                                                )
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        return Response::error(
                                            status_of(e.as_ref()).0,
                                            status_of(e.as_ref()).1,
                                            e.to_string(),
                                        )
                                    }
                                }
                            }
                        }
                        log_access(
                            root,
                            &who,
                            "git-v2-ack",
                            p,
                            &format!("{} have(s), {} shared", haves.len(), known.len()),
                        );
                        return Response::ok_with_type(
                            bytes,
                            "application/x-git-upload-pack-result",
                        );
                    }
                    if let Some(depth) = deepen {
                        return match crate::transport::http::open_repo_for_serve(root) {
                            Ok(served) => {
                                match crate::transport::gitserver::shallow_pack_with_filter_hash(
                                    served.objects,
                                    &wants,
                                    &haves,
                                    depth,
                                    &client_shallow,
                                    filter.as_ref(),
                                    served.hash,
                                ) {
                                    Ok(plan) => {
                                        let mut bytes = crate::transport::protocol_v2::shallow_info(
                                            &plan.shallow,
                                            &plan.unshallow,
                                        );
                                        bytes.extend(
                                            crate::transport::protocol_v2::fetch_response(
                                                &plan.pack,
                                            ),
                                        );
                                        log_access(
                                            root,
                                            &who,
                                            "git-v2-fetch-shallow",
                                            p,
                                            &format!(
                                                "{} object bytes, {} shallow, {} unshallow",
                                                plan.pack.len(),
                                                plan.shallow.len(),
                                                plan.unshallow.len()
                                            ),
                                        );
                                        Response::ok_with_type(
                                            bytes,
                                            "application/x-git-upload-pack-result",
                                        )
                                    }
                                    Err(e) => Response::error(
                                        status_of(e.as_ref()).0,
                                        status_of(e.as_ref()).1,
                                        e.to_string(),
                                    ),
                                }
                            }
                            Err(e) => Response::error(
                                status_of(e.as_ref()).0,
                                status_of(e.as_ref()).1,
                                e.to_string(),
                            ),
                        };
                    }

                    let v0_body =
                        crate::transport::protocol_v2::v0_fetch_body(&wants, &haves, done);
                    match crate::transport::gitserver::upload_pack_with_filter(
                        root,
                        &v0_body,
                        filter.as_ref(),
                    ) {
                        Ok(raw) => {
                            // `upload_pack` answers in v0 framing. The bytes it names are the answer;
                            // the header around them is the protocol.
                            let pack = strip_v0_framing(&raw);
                            let bytes = crate::transport::protocol_v2::fetch_response(&pack);
                            log_access(
                                root,
                                &who,
                                "git-v2-fetch",
                                p,
                                &format!("{} bytes", bytes.len()),
                            );
                            Response::ok_with_type(bytes, "application/x-git-upload-pack-result")
                        }
                        Err(e) => Response::error(
                            status_of(e.as_ref()).0,
                            status_of(e.as_ref()).1,
                            e.to_string(),
                        ),
                    }
                } else {
                    Response::error(
                        400,
                        "Bad Request",
                        "a v2 request must name command=ls-refs or command=fetch",
                    )
                }
            } else {
                match crate::transport::gitserver::upload_pack(root, &req.body) {
                    Ok(body) => {
                        log_access(
                            root,
                            &who,
                            "git-upload-pack",
                            p,
                            &format!("{} bytes", body.len()),
                        );
                        Response::ok_with_type(body, "application/x-git-upload-pack-result")
                    }
                    Err(e) => Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    ),
                }
            }
        }
        // One object, by its content hash. The unit a lazy mount needs and a bundle cannot give:
        // a clone of a 1 GB repository costs 2 GB on disk, and a reader that wants one file should
        // pay for one file. Content addressing means the id names the bytes, so there is no path
        // to scope against here - a token that knows a hash can fetch it, which is the property of
        // the design rather than an oversight (docs/credentials.md says so).
        ("POST", "/v1/objects") => {
            if !req.body_file.is_none() {
                return Response::error(
                    400,
                    "Bad Request",
                    "object batch must use a buffered JSON body",
                );
            }
            fetch_objects_batch(root, &req.body, &who)
        }
        ("GET", "/v1/object") => {
            let id = match req.param("id") {
                Some(i) => i.to_string(),
                None => return Response::error(400, "Bad Request", "id is required"),
            };
            if id.len() != 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
                return Response::error(400, "Bad Request", "an object id is 64 hex characters");
            }
            let conn = match crate::store::open_db(root) {
                Ok(c) => c,
                Err(_) => {
                    return Response::error(500, "Internal Server Error", "cannot open the store")
                }
            };
            match crate::store::get_object_bytes(&conn, &id) {
                Ok(bytes) => {
                    log_access(root, &who, "object", &id, &format!("{} bytes", bytes.len()));
                    Response::ok_with_type(bytes, "application/octet-stream")
                }
                Err(_) => Response::error(404, "Not Found", format!("no object {}", id)),
            }
        }
        ("GET", "/v1/tree") => super::read_api::tree(root, req, &who, grant.as_ref()),
        ("GET", "/v1/log") => super::read_api::log(root, req, &who, grant.as_ref()),
        ("GET", "/v1/history") => super::read_api::history(root, req, &who, grant.as_ref()),
        ("GET", "/v1/blame") => super::read_api::blame(root, req, &who, grant.as_ref()),
        ("GET", "/v1/diff") => super::read_api::diff(root, req, &who, grant.as_ref()),
        ("GET", "/v1/grep") => super::read_api::grep(root, req, &who, grant.as_ref()),
        ("GET", "/v1/merge-base") => super::read_api::merge_base(root, req, &who, grant.as_ref()),
        ("GET", "/v1/file") => {
            let path = match req.param("path") {
                Some(p) => p.to_string(),
                None => return Response::error(400, "Bad Request", "path is required"),
            };
            read_file_at(root, &path, req.param("rev"), &who, grant.as_ref())
        }
        ("POST", "/v1/changeset") => {
            let body = match req.body_text() {
                Some(b) => b,
                None => return Response::error(400, "Bad Request", "body must be UTF-8 JSON"),
            };
            let payload = match crate::support::json::parse(&body) {
                Ok(v) => v,
                Err(e) => return Response::error(400, "Bad Request", format!("bad JSON: {}", e)),
            };
            let body_expected = match crate::support::json::field(&payload, "expected_head") {
                Some(crate::support::json::Json::Str(value)) => Some(value.as_str()),
                Some(_) if req.expect_head.is_none() => {
                    return Response::error(400, "Bad Request", "expected_head must be a string");
                }
                _ => None,
            };
            let expected_head = req.expect_head.as_deref().or(body_expected);
            match create_changeset_from_json(root, &payload, &who, grant.as_ref(), expected_head) {
                Ok(v) => {
                    // `who` is the authenticated token name, which is the only
                    // identity worth auditing. The author the client claims is
                    // recorded in the detail, next to it, and never instead.
                    let claimed = crate::support::json::field(&payload, "author")
                        .and_then(crate::support::json::as_str)
                        .unwrap_or("-");
                    let detail = format!("claimed_author={} {}", claimed, v.render());
                    log_access(root, &who, "changeset", "-", &detail);
                    Response::ok_json(v)
                }
                Err(ChangeErr::Bad(msg)) => Response::error(400, "Bad Request", msg),
                Err(ChangeErr::Denied(msg)) => Response::error(403, "Forbidden", msg),
                Err(ChangeErr::NotFound(msg)) => Response::error(404, "Not Found", msg),
                Err(ChangeErr::Conflict(msg)) => Response::error(409, "Conflict", msg),
                // Nothing was written and nothing is wrong: another writer held the lock past
                // `busy_timeout`. 503 plus `Retry-After` is the one answer a client can act on
                // without reading the body; 500 told it to open a bug against a working server.
                Err(ChangeErr::Busy(msg)) => {
                    crate::transport::http::note_busy_503();
                    Response::error(503, "Service Unavailable", msg)
                }
                Err(ChangeErr::Internal(msg)) => Response::error(500, "Internal Server Error", msg),
            }
        }
        ("POST", "/v1/bundle") => {
            let branch = req.param("branch").unwrap_or("main");
            let expect_head = req.expect_head.clone();
            match receive_bundle(
                root,
                branch,
                &req.body,
                &who,
                grant.as_ref(),
                expect_head.as_deref(),
            ) {
                Ok(msg) => {
                    // A push brings history the same way an import does, so the blame it owes is
                    // recorded rather than rebuilt here: the reader builds the path it asks about.
                    if let Ok(conn) = crate::store::open_db(root) {
                        if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
                            eprintln!("recording pending blame after this push failed: {}", e);
                        }
                    }
                    Response::ok_text(msg)
                }
                Err(ApplyError::Rejected(msg)) => Response::error(409, "Conflict", msg),
                // Held lock, not a malformed bundle: 400 asked the client to fix a body that was
                // fine. 503 with `Retry-After` is the answer it can act on by sending it again.
                Err(ApplyError::Busy(msg)) => {
                    crate::transport::http::note_busy_503();
                    Response::error(503, "Service Unavailable", msg)
                }
                Err(ApplyError::Other(e)) => Response::error(400, "Bad Request", e.to_string()),
            }
        }
        // Streaming bundle upload. The reader wrote the body to a file, so this decodes from disk
        // and nothing in the request is held whole in memory. A body that arrived buffered (a test,
        // or a caller of an older build) still decodes from `req.body`.
        ("POST", "/v1/bundle/stream") => {
            let branch = req.param("branch").unwrap_or("main");
            let expect_head = req.expect_head.clone();
            let result = match &req.body_file {
                Some(path) => match std::fs::File::open(path) {
                    Ok(file) => {
                        let r = receive_bundle_stream(
                            root,
                            branch,
                            file,
                            &who,
                            grant.as_ref(),
                            expect_head.as_deref(),
                        );
                        let _ = std::fs::remove_file(path);
                        r
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(path);
                        return Response::error(
                            500,
                            "Internal Server Error",
                            format!("cannot read the uploaded body: {}", e),
                        );
                    }
                },
                None => receive_bundle_stream(
                    root,
                    branch,
                    std::io::Cursor::new(&req.body),
                    &who,
                    grant.as_ref(),
                    expect_head.as_deref(),
                ),
            };
            match result {
                Ok(msg) => {
                    if let Ok(conn) = crate::store::open_db(root) {
                        if let Err(e) = crate::repo::blame::mark_blame_pending(&conn) {
                            eprintln!("recording pending blame after this push failed: {}", e);
                        }
                    }
                    Response::ok_text(msg)
                }
                Err(ApplyError::Rejected(msg)) => Response::error(409, "Conflict", msg),
                // Held lock, not a malformed bundle: 400 asked the client to fix a body that was
                // fine. 503 with `Retry-After` is the answer it can act on by sending it again.
                Err(ApplyError::Busy(msg)) => {
                    crate::transport::http::note_busy_503();
                    Response::error(503, "Service Unavailable", msg)
                }
                Err(ApplyError::Other(e)) => Response::error(400, "Bad Request", e.to_string()),
            }
        }
        (_, p) if !p.starts_with("/v1/") => {
            Response::error(404, "Not Found", format!("unknown path {}", p))
        }
        (m, p) => Response::error(405, "Method Not Allowed", format!("{} {}", m, p)),
    };
    if req.method == "GET"
        && needed == Some(Role::Read)
        && (200..300).contains(&response.status)
        && path != "/v1/file"
    {
        let target = read_audit_target(req, path);
        crate::support::audit::record_with(
            root,
            &crate::support::audit::Event {
                who: &who,
                decision: crate::support::audit::Decision::Allowed,
                action: req.method.as_str(),
                target: &target,
                reason: "response returned",
                remote: None,
            },
            forward,
        );
    }
    response
}
