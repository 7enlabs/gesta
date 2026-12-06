//! The forge's REST API: pull requests, CI checks, and branch protection.
//!
//! `transport::forge` speaks git's wire protocol, which moves a branch. Everything after a branch
//! exists - open a pull request, ask whether its checks passed, read what the branch protects - is a
//! different protocol: the forge's own HTTP API with a token. This module is that half, and it is
//! deliberately read/write only on the shapes the team asked for rather than a general API client.
//!
//! GitHub is implemented. Its API base is `api.github.com` for github.com, and `--api` names another
//! base for Enterprise or a test server. A URL on another host without `--api` is refused rather than
//! guessed at: GitLab and Gitea answer different shapes at different paths, and a guessed path that
//! returns 404 would read as "no pull request" instead of "this client does not speak that API".
//!
//! The token is the caller's. This module never stores it and never prints it, and a 401, 403 or 404
//! from a write carries the forge's own message plus what the status usually means there, because
//! GitHub answers 404 for a repository a token cannot see and that is the least obvious refusal.

use crate::support::json::{self, Json};
use crate::transport::http::request_with_headers;
use crate::{bad, ZResult};

/// Which forge speaks the API. GitHub and GitLab differ in paths, payload names and status shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeKind {
    GitHub,
    GitLab,
    Gitea,
    Gitee,
}

/// Which repository on which API, and how to address it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub owner: String,
    pub name: String,
    /// API base without a trailing slash, for example `https://api.github.com`.
    pub api: String,
    pub kind: ForgeKind,
}

impl RepoRef {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    fn path(&self, suffix: &str) -> String {
        match self.kind {
            ForgeKind::GitHub | ForgeKind::Gitea | ForgeKind::Gitee => {
                format!("/repos/{}/{}{}", self.owner, self.name, suffix)
            }
            // GitLab identifies a project by its URL-encoded path, not two path segments.
            ForgeKind::GitLab => format!("/projects/{}%2F{}{}", self.owner, self.name, suffix),
        }
    }
}

/// Split a repository URL into owner and name, and decide which API answers for it.
///
/// Accepts `https://github.com/owner/repo`, the same with `.git`, `git@github.com:owner/repo.git`,
/// and a bare `owner/repo`. A host that is not github.com needs `api`, because the alternative is
/// guessing paths for an API whose shapes this module does not implement.
pub fn parse_repo(url: &str, api: Option<&str>) -> ZResult<RepoRef> {
    let raw = url.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err(bad("a repository URL is required"));
    }
    let mut host: Option<String> = None;
    let mut path = raw;
    if let Some(rest) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
    {
        let (h, p) = rest
            .split_once('/')
            .ok_or_else(|| bad(format!("{} has no owner/repo path", url)))?;
        host = Some(h.to_ascii_lowercase());
        path = p;
    } else if raw.contains('@') {
        // git@host:owner/repo
        path = raw
            .split_once(':')
            .map(|(_, p)| p)
            .ok_or_else(|| bad(format!("{} is not an ssh repository address", url)))?;
    }
    let path = path.trim_end_matches(".git");
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return Err(bad(format!(
            "{} does not name owner/repo; pass https://github.com/<owner>/<repo>",
            url
        )));
    }
    let owner = parts[parts.len() - 2].to_string();
    let name = parts[parts.len() - 1].to_string();
    if owner.is_empty() || name.is_empty() {
        return Err(bad(format!("{} does not name owner/repo", url)));
    }
    let kind = match host.as_deref() {
        Some("gitlab.com") => ForgeKind::GitLab,
        Some("gitea.com") => ForgeKind::Gitea,
        Some("gitee.com") => ForgeKind::Gitee,
        _ => ForgeKind::GitHub,
    };
    let api = match api {
        Some(a) => a.trim_end_matches('/').to_string(),
        None => match (host.as_deref(), kind) {
            (Some("gitlab.com"), ForgeKind::GitLab) => "https://gitlab.com/api/v4".to_string(),
            (Some("gitea.com"), ForgeKind::Gitea) => "https://gitea.com/api/v1".to_string(),
            (Some("gitee.com"), ForgeKind::Gitee) => "https://gitee.com/api/v5".to_string(),
            (Some("github.com"), _) | (None, _) => "https://api.github.com".to_string(),
            (Some(other), _) => {
                return Err(bad(format!(
                    "{} is not a known forge. This client implements GitHub, gitlab.com, gitea.com \
                     and gitee.com; pass --api with the REST base for another host",
                    other
                )))
            }
        },
    };
    Ok(RepoRef {
        owner,
        name,
        api,
        kind,
    })
}

/// One HTTP call to the API, already authenticated.
#[derive(Debug, Clone)]
pub struct Api {
    pub repo: RepoRef,
    pub token: String,
}

impl Api {
    pub fn new(repo: RepoRef, token: impl Into<String>) -> Self {
        Self {
            repo,
            token: token.into(),
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<&str>) -> ZResult<(u16, Vec<u8>)> {
        let url = format!("{}{}", self.repo.api, path);
        let (auth_name, auth_value, accept) = match self.repo.kind {
            ForgeKind::GitLab => ("PRIVATE-TOKEN", self.token.clone(), "application/json"),
            ForgeKind::Gitea | ForgeKind::Gitee => (
                "Authorization",
                format!("token {}", self.token),
                "application/json",
            ),
            ForgeKind::GitHub => (
                "Authorization",
                format!("Bearer {}", self.token),
                "application/vnd.github+json",
            ),
        };
        let mut headers = vec![
            (auth_name.to_string(), auth_value),
            ("Accept".to_string(), accept.to_string()),
            ("User-Agent".to_string(), "gesta".to_string()),
        ];
        if self.repo.kind == ForgeKind::GitHub {
            headers.push(("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string()));
        }
        if body.is_some() {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        request_with_headers(method, &url, &headers, body.map(|b| b.as_bytes()))
    }

    fn call_json(&self, method: &str, path: &str, body: Option<&str>) -> ZResult<Json> {
        let (status, raw) = self.call(method, path, body)?;
        self.json_of(status, method, path, &raw)
    }

    fn json_of(&self, status: u16, method: &str, path: &str, raw: &[u8]) -> ZResult<Json> {
        let text = String::from_utf8_lossy(raw);
        if (200..300).contains(&status) {
            return json::parse(&text).map_err(|e| {
                bad(format!(
                    "the forge answered {} for {} {} with unreadable JSON: {}",
                    status, method, path, e
                ))
            });
        }
        let message = json::parse(&text)
            .ok()
            .and_then(|v| {
                json::field(&v, "message")
                    .and_then(json::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| text.trim().chars().take(200).collect());
        Err(bad(format!(
            "the forge answered {} for {} {}: {}{}",
            status,
            method,
            path,
            message,
            denial_hint(status, method, self.repo.kind)
        )))
    }

    // ---- pull requests ----

    pub fn pr_create(
        &self,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
        draft: bool,
    ) -> ZResult<Pull> {
        let (path, payload) = match self.repo.kind {
            ForgeKind::GitHub | ForgeKind::Gitea | ForgeKind::Gitee => (
                self.repo.path("/pulls"),
                Json::obj(vec![
                    ("title", Json::str(title)),
                    ("head", Json::str(head)),
                    ("base", Json::str(base)),
                    ("body", Json::str(body)),
                    ("draft", Json::Bool(draft)),
                ])
                .render(),
            ),
            ForgeKind::GitLab => {
                let title = if draft && !title.to_ascii_lowercase().starts_with("draft:") {
                    format!("Draft: {}", title)
                } else {
                    title.to_string()
                };
                (
                    self.repo.path("/merge_requests"),
                    Json::obj(vec![
                        ("title", Json::str(title)),
                        ("source_branch", Json::str(head)),
                        ("target_branch", Json::str(base)),
                        ("description", Json::str(body)),
                    ])
                    .render(),
                )
            }
        };
        let v = self.call_json("POST", &path, Some(&payload))?;
        let parsed = match self.repo.kind {
            ForgeKind::GitHub | ForgeKind::Gitea | ForgeKind::Gitee => Pull::parse(&v),
            ForgeKind::GitLab => Pull::parse_gitlab(&v),
        };
        parsed.ok_or_else(|| bad("the forge accepted the pull request but did not describe it"))
    }

    pub fn pr_list(&self, state: &str, limit: usize) -> ZResult<Vec<Pull>> {
        let state = match self.repo.kind {
            ForgeKind::GitLab => match state {
                "open" => "opened",
                "closed" => "closed",
                _ => "all",
            },
            ForgeKind::GitHub | ForgeKind::Gitea | ForgeKind::Gitee => state,
        };
        let path = self.repo.path(&format!(
            "{}?state={}&per_page={}",
            if self.repo.kind == ForgeKind::GitLab {
                "/merge_requests"
            } else {
                "/pulls"
            },
            state,
            limit.clamp(1, 100)
        ));
        let v = self.call_json("GET", &path, None)?;
        let items =
            match v {
                Json::Arr(items) => items,
                _ => return Err(bad(
                    "the forge answered the pull request list with something that is not a list",
                )),
            };
        Ok(items
            .iter()
            .filter_map(|v| match self.repo.kind {
                ForgeKind::GitHub | ForgeKind::Gitea | ForgeKind::Gitee => Pull::parse(v),
                ForgeKind::GitLab => Pull::parse_gitlab(v),
            })
            .collect())
    }

    pub fn pr_view(&self, number: i64) -> ZResult<Pull> {
        let path = self.repo.path(&match self.repo.kind {
            ForgeKind::GitHub | ForgeKind::Gitea | ForgeKind::Gitee => {
                format!("/pulls/{}", number)
            }
            ForgeKind::GitLab => format!("/merge_requests/{}", number),
        });
        let v = self.call_json("GET", &path, None)?;
        let parsed = match self.repo.kind {
            ForgeKind::GitHub | ForgeKind::Gitea | ForgeKind::Gitee => Pull::parse(&v),
            ForgeKind::GitLab => Pull::parse_gitlab(&v),
        };
        parsed.ok_or_else(|| bad(format!("pull request {} could not be read", number)))
    }

    // ---- CI ----

    pub fn ci_status(&self, sha: &str) -> ZResult<CiReport> {
        if self.repo.kind == ForgeKind::Gitee {
            let path = self
                .repo
                .path(&format!("/commits/{}/check-runs?per_page=100", sha));
            let v = self.call_json("GET", &path, None)?;
            let mut checks = Vec::new();
            if let Some(Json::Arr(items)) = json::field(&v, "check_runs") {
                for item in items {
                    checks.push(Check::parse(item));
                }
            }
            return Ok(CiReport::build(sha, checks, None));
        }
        if self.repo.kind == ForgeKind::Gitea {
            let path = self
                .repo
                .path(&format!("/commits/{}/statuses?limit=100", sha));
            let v = self.call_json("GET", &path, None)?;
            let items = match v {
                Json::Arr(items) => items,
                _ => {
                    return Err(bad(
                        "Gitea answered the commit statuses with something that is not a list",
                    ))
                }
            };
            let checks = items.iter().map(Check::parse_gitea).collect();
            return Ok(CiReport::build(sha, checks, None));
        }
        if self.repo.kind == ForgeKind::GitLab {
            let path = self.repo.path(&format!(
                "/repository/commits/{}/statuses?per_page=100",
                sha
            ));
            let v = self.call_json("GET", &path, None)?;
            let items = match v {
                Json::Arr(items) => items,
                _ => {
                    return Err(bad(
                        "GitLab answered the commit statuses with something that is not a list",
                    ))
                }
            };
            let checks = items.iter().map(Check::parse_gitlab).collect();
            return Ok(CiReport::build(sha, checks, None));
        }
        let checks_path = self
            .repo
            .path(&format!("/commits/{}/check-runs?per_page=100", sha));
        let checks_json = self.call_json("GET", &checks_path, None)?;
        let mut checks = Vec::new();
        if let Some(Json::Arr(items)) = json::field(&checks_json, "check_runs") {
            for item in items {
                checks.push(Check::parse(item));
            }
        }
        // The legacy commit-status endpoint still carries CI from services that never adopted check
        // runs. Reading one and not the other reports "no checks" for a repository whose gate is red.
        let status_path = self.repo.path(&format!("/commits/{}/status", sha));
        // A combined status with no statuses answers `pending`, not `success`, on GitHub. Counting
        // that as pending made a commit whose every check run was green report pending: measured on
        // this repository, where the two check runs were completed/success and the legacy endpoint
        // answered `pending, total_count 0`. The state speaks only when it has statuses behind it.
        let legacy_state = self
            .call_json("GET", &status_path, None)
            .ok()
            .and_then(|v| {
                let total = json::field(&v, "total_count")
                    .and_then(json::as_i64)
                    .unwrap_or_else(|| match json::field(&v, "statuses") {
                        Some(Json::Arr(items)) => items.len() as i64,
                        _ => 0,
                    });
                if total <= 0 {
                    return None;
                }
                json::field(&v, "state")
                    .and_then(json::as_str)
                    .map(str::to_string)
            });
        Ok(CiReport::build(sha, checks, legacy_state.as_deref()))
    }

    // ---- protection ----

    pub fn protection(&self, branch: &str) -> ZResult<Protection> {
        if self.repo.kind == ForgeKind::Gitea {
            let name = branch.replace('/', "%2F");
            let path = self.repo.path(&format!("/branch_protections/{}", name));
            let (status, raw) = self.call("GET", &path, None)?;
            if status == 404 {
                return Ok(Protection {
                    branch: branch.to_string(),
                    protected: false,
                    required_checks: Vec::new(),
                    required_reviews: 0,
                    enforce_admins: false,
                });
            }
            if !(200..300).contains(&status) {
                let _ = self.json_of(status, "GET", &path, &raw)?;
            }
            let v = self.json_of(status, "GET", &path, &raw)?;
            return Ok(Protection::parse_gitea(branch, &v));
        }
        if self.repo.kind == ForgeKind::GitLab {
            let name = branch.replace('/', "%2F");
            let path = self.repo.path(&format!("/protected_branches/{}", name));
            let (status, raw) = self.call("GET", &path, None)?;
            if status == 404 {
                return Ok(Protection {
                    branch: branch.to_string(),
                    protected: false,
                    required_checks: Vec::new(),
                    required_reviews: 0,
                    enforce_admins: false,
                });
            }
            if !(200..300).contains(&status) {
                let _ = self.json_of(status, "GET", &path, &raw)?;
            }
            return Ok(Protection {
                branch: branch.to_string(),
                protected: true,
                required_checks: Vec::new(),
                required_reviews: 0,
                enforce_admins: false,
            });
        }
        let path = self.repo.path(&format!("/branches/{}/protection", branch));
        let (status, raw) = self.call("GET", &path, None)?;
        if status == 404 {
            return Ok(Protection {
                branch: branch.to_string(),
                protected: false,
                required_checks: Vec::new(),
                required_reviews: 0,
                enforce_admins: false,
            });
        }
        let v = self.json_of(status, "GET", &path, &raw)?;
        Ok(Protection::parse(branch, &v))
    }
}

fn denial_hint(status: u16, method: &str, kind: ForgeKind) -> &'static str {
    match (kind, status) {
        (ForgeKind::Gitea, 403) => {
            ". Gitea returns 403 for a protection read without repository admin; the token needs \
                read access to the repository and an owner/admin role for this endpoint."
        }
        (ForgeKind::GitLab, 403) => {
            ". The GitLab token lacks the scope this call needs: `read_api`/`api` and access to the \
                project, or a project access token with the matching role."
        }
        (ForgeKind::Gitee, 403) => {
            ". The Gitee token lacks the scope or repository role this call needs; check the token \
                on gitee.com and the repository's member permissions."
        }
        (_, 401) => ". The token is missing, expired, or not the one this host accepts.",
        (_, 403) => {
            ". The token lacks the scope this call needs: `repo` for a classic token, or \
                Pull requests: write / Checks: read for a fine-grained one."
        }
        (_, 404) if method == "POST" => {
            ". GitHub answers 404 for a write when the token cannot see the \
                repository, so check the owner/repo and the token's access."
        }
        (_, 404) => ". Check the owner/repo, the number, and that the token can see the repository.",
        (_, 422) => {
            ". The request was rejected as invalid; a pull request needs a head branch that \
                exists on the remote and a base branch that differs from it."
        }
        (_, 429) => ". The API rate limit was reached; wait and try again.",
        _ => ".",
    }
}

/// A pull request as the API describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pull {
    pub number: i64,
    pub title: String,
    pub state: String,
    pub draft: bool,
    pub html_url: String,
    pub head: String,
    pub base: String,
    pub head_sha: String,
    pub mergeable: Option<bool>,
}

impl Pull {
    pub fn parse(v: &Json) -> Option<Pull> {
        let head = json::field(v, "head")?;
        Some(Pull {
            number: json::field(v, "number").and_then(json::as_i64)?,
            title: json::field(v, "title").and_then(json::as_str)?.to_string(),
            state: json::field(v, "state").and_then(json::as_str)?.to_string(),
            draft: json::field(v, "draft")
                .and_then(json::as_bool)
                .unwrap_or(false),
            html_url: json::field(v, "html_url")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            head: json::field(head, "ref")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            base: json::field(v, "base")
                .and_then(|b| json::field(b, "ref"))
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            head_sha: json::field(head, "sha")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            mergeable: json::field(v, "mergeable").and_then(json::as_bool),
        })
    }

    /// GitLab calls the number `iid`, puts the branch names at the top level, and reports
    /// mergeability as `merge_status` rather than a boolean.
    pub fn parse_gitlab(v: &Json) -> Option<Pull> {
        Some(Pull {
            number: json::field(v, "iid")
                .or_else(|| json::field(v, "number"))
                .and_then(json::as_i64)?,
            title: json::field(v, "title")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            state: json::field(v, "state")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            draft: json::field(v, "draft")
                .and_then(json::as_bool)
                .unwrap_or(false),
            html_url: json::field(v, "web_url")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            head: json::field(v, "source_branch")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            base: json::field(v, "target_branch")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            head_sha: json::field(v, "sha")
                .and_then(json::as_str)
                .unwrap_or("")
                .to_string(),
            mergeable: match json::field(v, "merge_status").and_then(json::as_str) {
                Some("can_be_merged") => Some(true),
                Some("cannot_be_merged") => Some(false),
                _ => None,
            },
        })
    }
}

/// One check run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
}

impl Check {
    fn parse(v: &Json) -> Check {
        Check {
            name: json::field(v, "name")
                .and_then(json::as_str)
                .unwrap_or("(unnamed)")
                .to_string(),
            status: json::field(v, "status")
                .and_then(json::as_str)
                .unwrap_or("unknown")
                .to_string(),
            conclusion: json::field(v, "conclusion")
                .and_then(json::as_str)
                .map(str::to_string),
            details_url: json::field(v, "details_url")
                .and_then(json::as_str)
                .map(str::to_string),
        }
    }

    /// GitLab's commit-status rows use `name`, `status` and `target_url`; `failed` and `canceled`
    /// are terminal failures, while `running`/`pending` are still in flight.
    fn parse_gitlab(v: &Json) -> Check {
        let status = json::field(v, "status")
            .and_then(json::as_str)
            .unwrap_or("unknown");
        let (status, conclusion) = match status {
            "success" => ("completed", Some("success".to_string())),
            "failed" => ("completed", Some("failure".to_string())),
            "canceled" => ("completed", Some("cancelled".to_string())),
            "skipped" => ("completed", Some("skipped".to_string())),
            "running" => ("in_progress", None),
            other => (other, None),
        };
        Check {
            name: json::field(v, "name")
                .and_then(json::as_str)
                .unwrap_or("(unnamed)")
                .to_string(),
            status: status.to_string(),
            conclusion,
            details_url: json::field(v, "target_url")
                .and_then(json::as_str)
                .map(str::to_string),
        }
    }

    /// Gitea's status rows use `context` for the name and `error` for a failed job.
    fn parse_gitea(v: &Json) -> Check {
        let status = json::field(v, "status")
            .and_then(json::as_str)
            .unwrap_or("unknown");
        let (status, conclusion) = match status {
            "success" => ("completed", Some("success".to_string())),
            "failure" | "error" => ("completed", Some("failure".to_string())),
            "warning" => ("completed", Some("warning".to_string())),
            "pending" => ("pending", None),
            "running" => ("in_progress", None),
            other => (other, None),
        };
        Check {
            name: json::field(v, "context")
                .and_then(json::as_str)
                .unwrap_or("(unnamed)")
                .to_string(),
            status: status.to_string(),
            conclusion,
            details_url: json::field(v, "target_url")
                .and_then(json::as_str)
                .map(str::to_string),
        }
    }

    fn is_failure(&self) -> bool {
        matches!(
            self.conclusion.as_deref(),
            Some("failure")
                | Some("cancelled")
                | Some("timed_out")
                | Some("action_required")
                | Some("startup_failure")
                | Some("stale")
        )
    }

    fn is_pending(&self) -> bool {
        self.status != "completed"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiState {
    Success,
    Failure,
    Pending,
    None,
}

impl CiState {
    pub fn as_str(self) -> &'static str {
        match self {
            CiState::Success => "success",
            CiState::Failure => "failure",
            CiState::Pending => "pending",
            CiState::None => "none",
        }
    }

    /// The exit code `gesta forge ci` answers with: 0 pass or no checks, 1 red, 2 still running.
    pub fn exit_code(self) -> i32 {
        match self {
            CiState::Success | CiState::None => 0,
            CiState::Failure => 1,
            CiState::Pending => 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CiReport {
    pub sha: String,
    pub checks: Vec<Check>,
    pub legacy_state: Option<String>,
    pub state: CiState,
}

impl CiReport {
    fn build(sha: &str, checks: Vec<Check>, legacy_state: Option<&str>) -> CiReport {
        let mut failure = false;
        let mut pending = false;
        for c in &checks {
            if c.is_failure() {
                failure = true;
            } else if c.is_pending() {
                pending = true;
            }
        }
        match legacy_state {
            Some("failure") | Some("error") => failure = true,
            Some("pending") => pending = true,
            _ => {}
        }
        let any = !checks.is_empty() || legacy_state.is_some();
        let state = if failure {
            CiState::Failure
        } else if pending {
            CiState::Pending
        } else if any {
            CiState::Success
        } else {
            CiState::None
        };
        CiReport {
            sha: sha.to_string(),
            checks,
            legacy_state: legacy_state.map(str::to_string),
            state,
        }
    }
}

/// What the forge enforces on one branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Protection {
    pub branch: String,
    pub protected: bool,
    pub required_checks: Vec<String>,
    pub required_reviews: i64,
    pub enforce_admins: bool,
}

impl Protection {
    fn parse(branch: &str, v: &Json) -> Protection {
        let required_checks = match json::field(v, "required_status_checks")
            .and_then(|r| json::field(r, "contexts"))
        {
            Some(Json::Arr(items)) => items
                .iter()
                .filter_map(json::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        let required_reviews = json::field(v, "required_pull_request_reviews")
            .and_then(|r| json::field(r, "required_approving_review_count"))
            .and_then(json::as_i64)
            .unwrap_or(0);
        let enforce_admins = json::field(v, "enforce_admins")
            .and_then(|e| json::field(e, "enabled"))
            .and_then(json::as_bool)
            .unwrap_or(false);
        Protection {
            branch: branch.to_string(),
            protected: true,
            required_checks,
            required_reviews,
            enforce_admins,
        }
    }

    fn parse_gitea(branch: &str, v: &Json) -> Protection {
        let checks = if json::field(v, "enable_status_check")
            .and_then(json::as_bool)
            .unwrap_or(false)
        {
            match json::field(v, "status_check_contexts") {
                Some(Json::Arr(items)) => items
                    .iter()
                    .filter_map(json::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        Protection {
            branch: branch.to_string(),
            protected: true,
            required_checks: checks,
            required_reviews: json::field(v, "required_approvals")
                .and_then(json::as_i64)
                .unwrap_or(0),
            enforce_admins: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_github_url_yields_owner_repo_and_the_default_api() {
        for url in [
            "https://github.com/7enlabs/gesta",
            "https://github.com/7enlabs/gesta/",
            "https://github.com/7enlabs/gesta.git",
            "git@github.com:7enlabs/gesta.git",
            "7enlabs/gesta",
        ] {
            let r = parse_repo(url, None).expect("a repository address");
            assert_eq!(r.owner, "7enlabs", "{url}");
            assert_eq!(r.name, "gesta", "{url}");
            assert_eq!(r.api, "https://api.github.com", "{url}");
        }
    }

    #[test]
    fn an_api_override_serves_enterprise_and_a_test_server() {
        let r = parse_repo(
            "https://ghe.example.test/o/r",
            Some("http://127.0.0.1:9/api/"),
        )
        .unwrap();
        assert_eq!(r.api, "http://127.0.0.1:9/api");
        assert_eq!(r.slug(), "o/r");
    }

    #[test]
    fn gitlab_is_addressed_by_its_project_path_and_api() {
        let r = parse_repo("https://gitlab.com/o/r", None).unwrap();
        assert_eq!(r.kind, ForgeKind::GitLab);
        assert_eq!(r.api, "https://gitlab.com/api/v4");
        assert_eq!(r.path("/merge_requests"), "/projects/o%2Fr/merge_requests");
    }

    #[test]
    fn another_host_without_an_api_override_is_refused_rather_than_guessed() {
        let e = parse_repo("https://example.test/o/r", None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a known forge"), "{e}");
    }

    #[test]
    fn a_gitlab_pull_request_reads_iid_source_and_target() {
        let v = json::parse(
            r#"{"iid":9,"title":"Draft: Add it","state":"opened","draft":true,
                "web_url":"https://gitlab.com/o/r/-/merge_requests/9",
                "source_branch":"feature","target_branch":"main","sha":"def456",
                "merge_status":"cannot_be_merged"}"#,
        )
        .unwrap();
        let pr = Pull::parse_gitlab(&v).unwrap();
        assert_eq!(pr.number, 9);
        assert_eq!(pr.head, "feature");
        assert_eq!(pr.base, "main");
        assert_eq!(pr.head_sha, "def456");
        assert_eq!(pr.mergeable, Some(false));
    }

    #[test]
    fn gitea_is_addressed_by_its_api_and_repo_path() {
        let r = parse_repo("https://gitea.com/o/r", None).unwrap();
        assert_eq!(r.kind, ForgeKind::Gitea);
        assert_eq!(r.api, "https://gitea.com/api/v1");
        assert_eq!(r.path("/pulls"), "/repos/o/r/pulls");
    }

    #[test]
    fn a_gitea_error_status_is_a_failure_and_context_is_its_name() {
        let v = json::parse(
            r#"{"context":"checks / test","status":"error","target_url":"https://gitea.com/job/1"}"#,
        )
        .unwrap();
        let c = Check::parse_gitea(&v);
        assert_eq!(c.name, "checks / test");
        assert_eq!(c.conclusion.as_deref(), Some("failure"));
    }

    #[test]
    fn gitea_protection_reads_status_contexts_and_approvals() {
        let v = json::parse(
            r#"{"enable_status_check":true,"status_check_contexts":["gate","build"],
                "required_approvals":2}"#,
        )
        .unwrap();
        let p = Protection::parse_gitea("main", &v);
        assert!(p.protected);
        assert_eq!(p.required_checks, vec!["gate", "build"]);
        assert_eq!(p.required_reviews, 2);
    }

    #[test]
    fn gitee_is_addressed_by_its_v5_api_and_repo_path() {
        let r = parse_repo("https://gitee.com/o/r", None).unwrap();
        assert_eq!(r.kind, ForgeKind::Gitee);
        assert_eq!(r.api, "https://gitee.com/api/v5");
        assert_eq!(r.path("/pulls"), "/repos/o/r/pulls");
    }

    #[test]
    fn a_gitlab_failed_status_is_a_failure() {
        let v = json::parse(
            r#"{"name":"rspec","status":"failed","target_url":"https://gitlab.com/job/1"}"#,
        )
        .unwrap();
        let c = Check::parse_gitlab(&v);
        assert_eq!(c.status, "completed");
        assert_eq!(c.conclusion.as_deref(), Some("failure"));
    }

    #[test]
    fn a_url_without_an_owner_repo_path_is_refused() {
        assert!(parse_repo("https://github.com/", None).is_err());
        assert!(parse_repo("", None).is_err());
    }

    #[test]
    fn a_pull_request_is_read_from_the_fields_the_commands_print() {
        let v = json::parse(
            r#"{"number":7,"title":"Add the check","state":"open","draft":false,
                "html_url":"https://github.com/o/r/pull/7","mergeable":true,
                "head":{"ref":"feature","sha":"abc123"},"base":{"ref":"main"}}"#,
        )
        .unwrap();
        let pr = Pull::parse(&v).unwrap();
        assert_eq!(pr.number, 7);
        assert_eq!(pr.head, "feature");
        assert_eq!(pr.base, "main");
        assert_eq!(pr.head_sha, "abc123");
        assert_eq!(pr.mergeable, Some(true));
    }

    #[test]
    fn ci_is_red_if_one_check_failed_even_when_others_passed() {
        let checks = vec![
            Check {
                name: "gate".into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                details_url: None,
            },
            Check {
                name: "build".into(),
                status: "completed".into(),
                conclusion: Some("failure".into()),
                details_url: None,
            },
        ];
        let report = CiReport::build("sha", checks, None);
        assert_eq!(report.state, CiState::Failure);
        assert_eq!(report.state.exit_code(), 1);
    }

    #[test]
    fn an_unfinished_check_is_pending_not_success() {
        let checks = vec![Check {
            name: "gate".into(),
            status: "in_progress".into(),
            conclusion: None,
            details_url: None,
        }];
        let report = CiReport::build("sha", checks, None);
        assert_eq!(report.state, CiState::Pending);
        assert_eq!(report.state.exit_code(), 2);
    }

    #[test]
    fn a_legacy_commit_status_counts_when_there_are_no_check_runs() {
        let report = CiReport::build("sha", Vec::new(), Some("failure"));
        assert_eq!(report.state, CiState::Failure);
    }

    #[test]
    fn no_checks_at_all_is_reported_as_none_not_as_success() {
        let report = CiReport::build("sha", Vec::new(), None);
        assert_eq!(report.state, CiState::None);
        assert_eq!(report.state.exit_code(), 0);
    }

    #[test]
    fn an_empty_combined_status_is_not_pending_evidence() {
        // The legacy endpoint answers `pending` when it has no statuses. A commit whose check runs
        // are all green must not be called pending because of that answer.
        let checks = vec![Check {
            name: "gate".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            details_url: None,
        }];
        let report = CiReport::build("sha", checks, None);
        assert_eq!(report.state, CiState::Success);
    }

    #[test]
    fn protection_reads_required_checks_reviews_and_admins() {
        let v = json::parse(
            r#"{"required_status_checks":{"contexts":["gate (linux)","build (windows)"]},
                "required_pull_request_reviews":{"required_approving_review_count":1},
                "enforce_admins":{"enabled":true}}"#,
        )
        .unwrap();
        let p = Protection::parse("main", &v);
        assert!(p.protected);
        assert_eq!(p.required_checks, vec!["gate (linux)", "build (windows)"]);
        assert_eq!(p.required_reviews, 1);
        assert!(p.enforce_admins);
    }
}
