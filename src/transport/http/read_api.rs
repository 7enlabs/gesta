//! Read endpoints over the same queries the local commands answer.
//!
//! Every answer is built by the same function the CLI's `--json` form calls, so a remote reader
//! and a local one cannot disagree about what a log entry or a diff looks like. These endpoints
//! read across the whole history, so a token scoped to particular paths or branches is refused
//! here; such a token should use `/v1/file` instead.

use super::*;

const SCOPED_READ_MESSAGE: &str = "this token is scoped to particular paths or branches, and this \
endpoint reads whole-repository history; use /v1/file for a scoped read, or ask for an unscoped token";

fn denial(grant: Option<&crate::transport::auth::Grant>) -> Option<&'static str> {
    match grant {
        Some(g) if !g.scope.is_empty() || !g.branches.is_empty() => {
            Some("scoped token asked for a whole-history read")
        }
        _ => None,
    }
}

fn flag(req: &Request, name: &str) -> bool {
    matches!(req.param(name), Some("1") | Some("true") | Some("yes"))
}

fn conn(root: &Path) -> Result<rusqlite::Connection, Response> {
    crate::store::open_db(root)
        .map_err(|_| Response::error(500, "Internal Server Error", "cannot open the store"))
}

fn failed(e: Box<dyn std::error::Error>) -> Response {
    Response::error(400, "Bad Request", e.to_string())
}

/// Record path-addressable successful reads in the structured audit, not only in access.log.
/// Route-level audit identifies `/v1/history` or `/v1/blame`; this event identifies the protected
/// path whose content or history was returned.
fn audit_path_read(root: &Path, who: &str, path: &str, action: &str) {
    crate::support::audit::record(
        root,
        &crate::support::audit::Event {
            who,
            decision: crate::support::audit::Decision::Allowed,
            action,
            target: path,
            reason: "",
            remote: None,
        },
    );
}

/// A repository-relative path, checked before it is joined to the working tree.
///
/// The CLI runs as the person who owns the checkout, so `gesta blame ../secret` only reads what
/// that person could already read. A server runs for whoever holds a token, and `join` follows
/// `..` and symlinks out of the repository.
fn repo_path(root: &Path, raw: &str) -> Result<String, Response> {
    let rel = crate::normalise(raw.trim());
    let components: Vec<_> = std::path::Path::new(&rel).components().collect();
    if rel.is_empty()
        || components.iter().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(Response::error(
            400,
            "Bad Request",
            "path must be relative and stay inside the repository",
        ));
    }
    let base = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if let Ok(real) = std::fs::canonicalize(root.join(&rel)) {
        if !real.starts_with(&base) {
            return Err(Response::error(
                400,
                "Bad Request",
                "path must be relative and stay inside the repository",
            ));
        }
    }
    Ok(rel)
}

macro_rules! gated {
    ($root:expr, $who:expr, $grant:expr, $c:ident, $body:block) => {{
        if let Some(reason) = denial($grant) {
            return Response::error(
                403,
                "Forbidden",
                format!("{}: {}", SCOPED_READ_MESSAGE, reason),
            );
        }
        let $c = match conn($root) {
            Ok(c) => c,
            Err(r) => return r,
        };
        let _ = $who;
        $body
    }};
}

pub(super) fn log(
    root: &Path,
    req: &Request,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    gated!(root, who, grant, conn, {
        let limit = req
            .param("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(20);
        match crate::cli::log_json_value(
            &conn,
            limit,
            flag(req, "envelope"),
            req.param("author"),
            req.param("grep"),
            req.param("revset"),
        ) {
            Ok(v) => {
                log_access(root, who, "log", "-", &format!("limit={}", limit));
                Response::ok_json(crate::cli::jsonutil::with_schema(v))
            }
            Err(e) => failed(e),
        }
    })
}

pub(super) fn history(
    root: &Path,
    req: &Request,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    let path = match req.param("path") {
        Some(p) => p.to_string(),
        None => return Response::error(400, "Bad Request", "path is required"),
    };
    gated!(root, who, grant, conn, {
        let path = match repo_path(root, &path) {
            Ok(path) => path,
            Err(r) => return r,
        };
        match crate::cli::history_json(&conn, &path) {
            Ok(v) => {
                log_access(root, who, "history", &path, "");
                audit_path_read(root, who, &path, "history");
                Response::ok_json(crate::cli::jsonutil::with_schema(v))
            }
            Err(e) => failed(e),
        }
    })
}

pub(super) fn tree(
    root: &Path,
    req: &Request,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    gated!(root, who, grant, conn, {
        let prefix = match req.param("path") {
            Some(p) if !p.trim().is_empty() => match repo_path(root, p) {
                Ok(path) => Some(path),
                Err(r) => return r,
            },
            _ => None,
        };
        let rev = req.param("rev").filter(|r| !r.trim().is_empty());
        match crate::cli::ls_json_sized_value(&conn, rev, prefix.as_deref()) {
            Ok(v) => {
                log_access(
                    root,
                    who,
                    "tree",
                    prefix.as_deref().unwrap_or("-"),
                    rev.unwrap_or("HEAD"),
                );
                if let Some(path) = prefix.as_deref() {
                    audit_path_read(root, who, path, "tree");
                }
                Response::ok_json(crate::cli::jsonutil::with_schema(v))
            }
            Err(e) => failed(e),
        }
    })
}

pub(super) fn blame(
    root: &Path,
    req: &Request,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    let path = match req.param("path") {
        Some(p) => p.to_string(),
        None => return Response::error(400, "Bad Request", "path is required"),
    };
    gated!(root, who, grant, conn, {
        let rel = match repo_path(root, &path) {
            Ok(rel) => rel,
            Err(r) => return r,
        };
        let ignore: Vec<String> = match req.param("ignore_rev") {
            Some(v) if !v.is_empty() => v.split(',').map(|s| s.to_string()).collect(),
            _ => crate::cli::resolve_ignore_list(root, &[]),
        };
        if let Err(e) = crate::repo::blame::ensure_blame(&conn, &rel) {
            return failed(e);
        }
        let content = match crate::cli::read_blame_content(root, &conn, &rel) {
            Ok(c) => c,
            Err(e) => return failed(e),
        };
        match crate::cli::blame_json_value(&conn, &rel, &content, ignore) {
            Ok(v) => {
                log_access(root, who, "blame", &rel, "");
                audit_path_read(root, who, &rel, "blame");
                Response::ok_json(crate::cli::jsonutil::with_schema(v))
            }
            Err(e) => failed(e),
        }
    })
}

pub(super) fn diff(
    root: &Path,
    req: &Request,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    gated!(root, who, grant, conn, {
        let name_only = flag(req, "name_only");
        let result = if let Some(id) = req.param("changeset") {
            match crate::store::resolve_rev(&conn, id) {
                Ok(Some(resolved)) => {
                    crate::cli::changeset_diff_json_value(&conn, &resolved, name_only)
                }
                Ok(None) => {
                    return Response::error(404, "Not Found", format!("no such revision: {}", id))
                }
                Err(e) => return failed(e),
            }
        } else if req.param("from").is_some() || req.param("to").is_some() {
            let resolve = |v: Option<&str>| -> Result<Option<String>, Response> {
                match v {
                    Some("") => Ok(None),
                    Some(s) => match crate::store::resolve_rev(&conn, s) {
                        Ok(Some(r)) => Ok(Some(r)),
                        Ok(None) => Err(Response::error(
                            404,
                            "Not Found",
                            format!("no such revision: {}", s),
                        )),
                        Err(e) => Err(failed(e)),
                    },
                    None => Ok(None),
                }
            };
            let from = match resolve(req.param("from")) {
                Ok(v) => v,
                Err(r) => return r,
            };
            let to = match resolve(req.param("to")) {
                Ok(v) => v,
                Err(r) => return r,
            };
            crate::cli::diff_range_json_value(&conn, from.as_deref(), to.as_deref(), name_only)
        } else {
            match crate::store::current_branch(&conn) {
                Ok(branch) => crate::cli::worktree_diff_json_value(&conn, root, &branch),
                Err(e) => return failed(e),
            }
        };
        match result {
            Ok(v) => {
                log_access(root, who, "diff", "-", "");
                Response::ok_json(crate::cli::jsonutil::with_schema(v))
            }
            Err(e) => failed(e),
        }
    })
}

pub(super) fn grep(
    root: &Path,
    req: &Request,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    let pattern = match req.param("pattern") {
        Some(p) => p.to_string(),
        None => return Response::error(400, "Bad Request", "pattern is required"),
    };
    gated!(root, who, grant, conn, {
        let s = crate::cli::Search {
            pattern,
            history: flag(req, "history"),
            ignore_case: flag(req, "ignore_case"),
            word: flag(req, "word"),
            regex: flag(req, "regex"),
            path: req.param("path").map(|s| s.to_string()),
            limit: req
                .param("limit")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(5000),
            files_with_matches: flag(req, "files_with_matches"),
            max_line: req
                .param("max_line")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0),
        };
        match crate::cli::grep_json_value(&conn, root, &s) {
            Ok(v) => {
                log_access(root, who, "grep", &s.path.clone().unwrap_or_default(), "");
                Response::ok_json(crate::cli::jsonutil::with_schema(v))
            }
            Err(e) => failed(e),
        }
    })
}

pub(super) fn merge_base(
    root: &Path,
    req: &Request,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    let (a, b) = match (req.param("a"), req.param("b")) {
        (Some(a), Some(b)) => (a.to_string(), b.to_string()),
        _ => return Response::error(400, "Bad Request", "a and b are required"),
    };
    gated!(root, who, grant, conn, {
        match crate::cli::merge_base_json_value(&conn, &a, &b) {
            Ok(v) => {
                log_access(root, who, "merge-base", "-", &format!("{} {}", a, b));
                Response::ok_json(crate::cli::jsonutil::with_schema(v))
            }
            Err(e) => failed(e),
        }
    })
}
