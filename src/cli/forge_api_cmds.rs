//! `gesta forge pr|ci|protection`: the forge's REST API from the command line.
//!
//! The commands are thin on purpose. `transport::forge_api` owns the paths, the response shapes and
//! the meaning of a red check; this file turns flags into a call and a result into text or JSON.
//! Every command refuses without a token, because the API answers 401 for a private repository and a
//! 401 that arrives after a long round trip reads as a network problem.

use crate::cli::jsonutil;
use crate::support::error::{Code, Error};
use crate::support::json::Json;
use crate::transport::forge_api::{self, Api, CiReport, Protection, Pull};
use crate::ZResult;

fn usage(msg: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(Error::new(Code::Usage, msg.into()))
}

fn api_for(url: &str, token: Option<&str>, api: Option<&str>) -> ZResult<Api> {
    let tok = token
        .map(str::to_string)
        .or_else(|| std::env::var("GESTA_FORGE_TOKEN").ok())
        .filter(|t| !t.is_empty());
    let tok = tok.ok_or_else(|| {
        usage(
            "no token: pass --token or set GESTA_FORGE_TOKEN. The token is never read from the \
             repository and never printed",
        )
    })?;
    let repo = forge_api::parse_repo(url, api)?;
    Ok(Api::new(repo, tok))
}

fn pull_json(p: &Pull) -> Json {
    Json::obj(vec![
        ("number", Json::int(p.number)),
        ("title", Json::str(p.title.clone())),
        ("state", Json::str(p.state.clone())),
        ("draft", Json::Bool(p.draft)),
        ("url", Json::str(p.html_url.clone())),
        ("head", Json::str(p.head.clone())),
        ("base", Json::str(p.base.clone())),
        ("head_sha", Json::str(p.head_sha.clone())),
        (
            "mergeable",
            match p.mergeable {
                Some(b) => Json::Bool(b),
                None => Json::Null,
            },
        ),
    ])
}

fn check_json(c: &forge_api::Check) -> Json {
    Json::obj(vec![
        ("name", Json::str(c.name.clone())),
        ("status", Json::str(c.status.clone())),
        (
            "conclusion",
            match &c.conclusion {
                Some(s) => Json::str(s.clone()),
                None => Json::Null,
            },
        ),
        (
            "details_url",
            match &c.details_url {
                Some(s) => Json::str(s.clone()),
                None => Json::Null,
            },
        ),
    ])
}

fn print_pull(p: &Pull) {
    let mergeable = match p.mergeable {
        Some(true) => "mergeable",
        Some(false) => "not mergeable",
        None => "mergeability unknown",
    };
    println!(
        "#{} {} {} -> {} ({})",
        p.number, p.state, p.head, p.base, mergeable
    );
    if !p.title.is_empty() {
        println!("  {}", p.title);
    }
    if !p.html_url.is_empty() {
        println!("  {}", p.html_url);
    }
}

/// Everything one `pr create` invocation carries. A struct rather than eight positional parameters:
/// two of the strings are easy to swap and the compiler would not say so.
pub struct PrCreate<'a> {
    pub url: &'a str,
    pub title: &'a str,
    pub head: &'a str,
    pub base: &'a str,
    pub body: &'a str,
    pub draft: bool,
    pub token: Option<&'a str>,
    pub api: Option<&'a str>,
    pub json: bool,
}

pub fn cmd_forge_pr_create(o: PrCreate<'_>) -> ZResult<()> {
    let client = api_for(o.url, o.token, o.api)?;
    let pull = client.pr_create(o.title, o.head, o.base, o.body, o.draft)?;
    if o.json {
        jsonutil::emit(Json::obj(vec![
            ("repo", Json::str(client.repo.slug())),
            ("pull", pull_json(&pull)),
        ]));
    } else {
        println!(
            "opened #{} {} ({} -> {})",
            pull.number, pull.html_url, pull.head, pull.base
        );
    }
    Ok(())
}

pub fn cmd_forge_pr_list(
    url: &str,
    state: &str,
    limit: usize,
    token: Option<&str>,
    api: Option<&str>,
    json: bool,
) -> ZResult<()> {
    let client = api_for(url, token, api)?;
    let pulls = client.pr_list(state, limit)?;
    if json {
        jsonutil::emit(Json::obj(vec![
            ("repo", Json::str(client.repo.slug())),
            ("count", Json::int(pulls.len() as i64)),
            ("pulls", Json::arr(pulls.iter().map(pull_json).collect())),
        ]));
    } else if pulls.is_empty() {
        println!("no {} pull requests on {}", state, client.repo.slug());
    } else {
        for p in &pulls {
            println!(
                "#{} {} {} -> {}  {}",
                p.number, p.state, p.head, p.base, p.title
            );
        }
    }
    Ok(())
}

pub fn cmd_forge_pr_view(
    url: &str,
    number: i64,
    token: Option<&str>,
    api: Option<&str>,
    json: bool,
) -> ZResult<()> {
    let client = api_for(url, token, api)?;
    let pull = client.pr_view(number)?;
    if json {
        jsonutil::emit(Json::obj(vec![
            ("repo", Json::str(client.repo.slug())),
            ("pull", pull_json(&pull)),
        ]));
    } else {
        print_pull(&pull);
    }
    Ok(())
}

fn print_ci(report: &CiReport) {
    println!("{}: {}", report.sha, report.state.as_str());
    for c in &report.checks {
        match &c.conclusion {
            Some(conclusion) => println!("  {}: {}/{}", c.name, c.status, conclusion),
            None => println!("  {}: {}", c.name, c.status),
        }
    }
    if let Some(legacy) = &report.legacy_state {
        println!("  commit status: {}", legacy);
    }
}

/// Report CI for a commit or a pull request's head. The returned code is the shell code:
/// 0 pass or no checks, 1 red, 2 still running.
pub fn cmd_forge_ci(
    url: &str,
    sha: Option<&str>,
    pr: Option<i64>,
    token: Option<&str>,
    api: Option<&str>,
    json: bool,
) -> ZResult<i32> {
    let client = api_for(url, token, api)?;
    let sha = match (sha, pr) {
        (Some(s), None) => s.to_string(),
        (None, Some(n)) => {
            let pull = client.pr_view(n)?;
            if pull.head_sha.is_empty() {
                return Err(usage(format!(
                    "pull request {} does not name a head commit",
                    n
                )));
            }
            pull.head_sha
        }
        (Some(_), Some(_)) => {
            return Err(usage("pass --sha or --pr, not both"));
        }
        (None, None) => {
            return Err(usage(
                "pass --sha <commit> or --pr <number>: CI belongs to a commit",
            ));
        }
    };
    let report = client.ci_status(&sha)?;
    if json {
        jsonutil::emit(Json::obj(vec![
            ("repo", Json::str(client.repo.slug())),
            ("sha", Json::str(report.sha.clone())),
            ("state", Json::str(report.state.as_str())),
            (
                "checks",
                Json::arr(report.checks.iter().map(check_json).collect()),
            ),
            (
                "legacy_state",
                match &report.legacy_state {
                    Some(s) => Json::str(s.clone()),
                    None => Json::Null,
                },
            ),
        ]));
    } else {
        print_ci(&report);
    }
    Ok(report.state.exit_code())
}

pub fn cmd_forge_protection(
    url: &str,
    branch: &str,
    token: Option<&str>,
    api: Option<&str>,
    json: bool,
) -> ZResult<()> {
    let client = api_for(url, token, api)?;
    let p: Protection = client.protection(branch)?;
    if json {
        jsonutil::emit(Json::obj(vec![
            ("repo", Json::str(client.repo.slug())),
            ("branch", Json::str(p.branch.clone())),
            ("protected", Json::Bool(p.protected)),
            (
                "required_checks",
                Json::arr(
                    p.required_checks
                        .iter()
                        .map(|s| Json::str(s.clone()))
                        .collect(),
                ),
            ),
            ("required_reviews", Json::int(p.required_reviews)),
            ("enforce_admins", Json::Bool(p.enforce_admins)),
        ]));
    } else if !p.protected {
        println!("{}: not protected", p.branch);
    } else {
        println!("{}: protected", p.branch);
        if p.required_checks.is_empty() {
            println!("  required checks: none");
        } else {
            println!("  required checks: {}", p.required_checks.join(", "));
        }
        println!("  required reviews: {}", p.required_reviews);
        println!(
            "  applies to admins: {}",
            if p.enforce_admins { "yes" } else { "no" }
        );
    }
    Ok(())
}
