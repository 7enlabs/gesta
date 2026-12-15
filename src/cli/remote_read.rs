//! Client side of the read API: `gesta --remote <name> log --json`.
//!
//! The URL and token come from the same place push and pull read them, so a remote configured once
//! works for both directions. A value that starts with `http://` or `https://` is treated as a base
//! URL, and the token is then read from `GESTA_REMOTE_TOKEN`; nothing else on the machine is
//! consulted for an ad-hoc URL.

use super::*;
use crate::support::error::Code;
use crate::support::error::Error as SupportError;
use crate::Cmd;

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn opt(query: &mut Vec<(String, String)>, key: &str, value: Option<&str>) {
    if let Some(v) = value {
        query.push((key.to_string(), v.to_string()));
    }
}

fn flag(query: &mut Vec<(String, String)>, key: &str, on: bool) {
    if on {
        query.push((key.to_string(), "1".to_string()));
    }
}

fn request_url(
    remote: &str,
    path: &str,
    query: &[(String, String)],
) -> ZResult<(String, Option<String>, Option<String>)> {
    let is_url = remote.starts_with("http://") || remote.starts_with("https://");
    let (base, token, pin) = if is_url {
        (
            remote.trim_end_matches('/').to_string(),
            std::env::var("GESTA_REMOTE_TOKEN").ok(),
            None,
        )
    } else {
        let (_root, conn) = open_repo()?;
        let url = cli_remote::remote_url(&conn, remote)?;
        let token = cli_remote::remote_token(&conn, remote)?;
        let pin = cli_remote::remote_pin(&conn, remote)?;
        (url.trim_end_matches('/').to_string(), token, pin)
    };
    let mut url = format!("{}{}", base, path);
    for (i, (k, v)) in query.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        url.push_str(k);
        url.push('=');
        url.push_str(&encode(v));
    }
    Ok((url, token, pin))
}

/// Run `cmd` against `remote` when the command is one of the read commands.
///
/// Returns `Ok(false)` for a command with no remote form so the caller can report a usage mistake
/// rather than pretending it ran somewhere.
pub fn run(remote: &str, cmd: &Cmd, json: bool) -> ZResult<bool> {
    if !json {
        return Err(bad(
            "a remote read prints JSON; add --json so the caller knows what it is parsing",
        ));
    }
    let (path, query, label): (&str, Vec<(String, String)>, &str) = match cmd {
        Cmd::Log {
            limit,
            author,
            grep,
            revset,
            envelope,
            ..
        } => {
            let mut q = Vec::new();
            q.push(("limit".to_string(), limit.to_string()));
            opt(&mut q, "author", author.as_deref());
            opt(&mut q, "grep", grep.as_deref());
            opt(&mut q, "revset", revset.as_deref());
            flag(&mut q, "envelope", *envelope);
            ("/v1/log", q, "log")
        }
        Cmd::Diff {
            changeset,
            from,
            to,
            name_only,
        } => {
            let mut q = Vec::new();
            opt(&mut q, "changeset", changeset.as_deref());
            opt(&mut q, "from", from.as_deref());
            opt(&mut q, "to", to.as_deref());
            flag(&mut q, "name_only", *name_only);
            ("/v1/diff", q, "diff")
        }
        Cmd::Blame { file, ignore_rev } => {
            let Some(file) = file.as_deref() else {
                return Err(bad("blame over --remote needs a file path"));
            };
            let mut q = vec![("path".to_string(), file.to_string())];
            if !ignore_rev.is_empty() {
                q.push(("ignore_rev".to_string(), ignore_rev.join(",")));
            }
            ("/v1/blame", q, "blame")
        }
        Cmd::History { file } => {
            let Some(file) = file.as_deref() else {
                return Err(bad("history over --remote needs a file path"));
            };
            (
                "/v1/history",
                vec![("path".to_string(), file.to_string())],
                "history",
            )
        }
        Cmd::Grep {
            pattern,
            history,
            ignore_case,
            word,
            regex,
            path: prefix,
            limit,
            files_with_matches,
            max_line,
        } => {
            let Some(pattern) = pattern.as_deref() else {
                return Err(bad("grep over --remote needs a pattern"));
            };
            let mut q = vec![("pattern".to_string(), pattern.to_string())];
            flag(&mut q, "history", *history);
            flag(&mut q, "ignore_case", *ignore_case);
            flag(&mut q, "word", *word);
            flag(&mut q, "regex", *regex);
            opt(&mut q, "path", prefix.as_deref());
            q.push(("limit".to_string(), limit.to_string()));
            flag(&mut q, "files_with_matches", *files_with_matches);
            if *max_line > 0 {
                q.push(("max_line".to_string(), max_line.to_string()));
            }
            ("/v1/grep", q, "grep")
        }
        Cmd::MergeBase { a, b } => {
            let (Some(a), Some(b)) = (a.as_deref(), b.as_deref()) else {
                return Err(bad(
                    "merge-base needs two revisions, for example `gesta merge-base main feature`",
                ));
            };
            let mut q = Vec::new();
            opt(&mut q, "a", Some(a));
            opt(&mut q, "b", Some(b));
            ("/v1/merge-base", q, "merge-base")
        }
        _ => return Ok(false),
    };
    let (url, token, pin) = request_url(remote, path, &query)?;
    let (status, body) = crate::transport::http::request_with_pin(
        "GET",
        &url,
        None,
        token.as_deref(),
        pin.as_deref(),
    )?;
    if status == 401 || status == 403 {
        return Err(Box::new(SupportError::new(
            Code::Auth,
            format!(
                "remote {} rejected the read of {} ({}): {}",
                remote,
                label,
                status,
                String::from_utf8_lossy(&body).trim()
            ),
        )));
    }
    if status != 200 {
        return Err(bad(format!(
            "remote {} answered {} to {}: {}",
            remote,
            status,
            label,
            String::from_utf8_lossy(&body).trim()
        )));
    }
    let text = String::from_utf8_lossy(&body);
    println!("{}", text.trim_end());
    Ok(true)
}
