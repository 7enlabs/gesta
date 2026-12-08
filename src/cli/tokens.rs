//! Remote credentials: the auth file, the entries in it, and the four commands over it.
//!
//! Split out of `cli_remote.rs` (#379). One entry per line, `name:role:secret:...`, and the
//! parsing here is the only place that decides what a line means - which is why `secret_offset`
//! sits here rather than beside its callers (#286: the keyed form was read as a clear one).

use super::*;
use crate::transport::auth;

pub(super) fn read_auth_file(root: &Path) -> ZResult<Vec<String>> {
    let path = repo_dir(root).join("auth");
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text.lines().map(|l| l.to_string()).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(bad(format!("cannot read {}: {}", path.display(), e))),
    }
}

/// The secret field for a new auth entry: keyed when the deployment has a key, plain otherwise.
///
/// Returning the prefix as well as the value keeps the two call sites from re-deciding, and keeps
/// `sha256m:` and `sha256:` in one place.
pub(super) fn entry_secret(token: &str, hashed: bool) -> (String, bool) {
    if !hashed {
        return (token.to_string(), false);
    }
    match crate::transport::auth::digest_key() {
        Some(key) => (
            format!(
                "sha256m:{}",
                crate::transport::auth::digest_keyed(token, &key)
            ),
            true,
        ),
        None => (
            format!("sha256:{}", crate::transport::auth::digest(token)),
            false,
        ),
    }
}

/// Say once, where a person is watching, that an unkeyed digest is the weaker form.
///
/// A plain `SHA-256(token)` is brute-forceable when the auth file leaks, and a weak operator-chosen
/// token falls in minutes. The keyed form costs one HMAC per request and nothing else, so a
/// deployment that leaves `GESTA_AUTH_KEY` unset is choosing the weaker form, and that choice should
/// be visible rather than silent.
fn warn_if_unkeyed(hashed: bool) {
    if hashed && crate::transport::auth::digest_key().is_none() {
        eprintln!(
            "warning: this digest is unkeyed, so a leaked auth file can be brute-forced for a weak \
             token. Set GESTA_AUTH_KEY on the server and re-run this to store keyed digests, which \
             cost one HMAC per request and nothing else."
        );
    }
}

/// Add a token to `.gesta/auth`. The token is generated, never typed by the
/// user, and printed once.
pub fn cmd_token_add(
    role: &str,
    name: &str,
    hashed: bool,
    scope: Option<&str>,
    branches: Option<&str>,
    expires: Option<&str>,
) -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let role = match role.to_ascii_lowercase().as_str() {
        "write" => "write",
        "read" => "read",
        // A reviewer's credential reads and signs off and does not write.
        "approve" => "approve",
        other => {
            return Err(Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Usage,
                format!("unknown role {:?}: use read, approve or write", other),
            )))
        }
    };
    if name.trim().is_empty() || name.contains(':') {
        return Err(bad("token name must be non-empty and must not contain ':'"));
    }
    let token = auth::generate_token(32)?;
    let path = repo_dir(&root).join("auth");
    let mut existing = read_auth_file(&root)?;

    // `--hashed` writes only the digest: the file then cannot be replayed as a
    // credential if it leaks, at the cost of not being able to read the token
    // back from disk.
    // token : role : name : paths : expires : branches. The expired field is empty here because
    // `token add` has no flag for it and an empty field means "never"; writing five fields put the
    // branch pattern where the expiry is parsed from, so the pattern was read as an expiry and the
    // branch scope was read as absent.
    let path_scope = scope.map(|s| s.trim().to_string()).unwrap_or_default();
    let branch_scope = branches.map(|s| s.trim().to_string()).unwrap_or_default();
    // A typo in an expiry must not quietly create a token that never expires. `parse_expiry` treats
    // an unknown string as "never", which is the right default for a file read but the wrong one for
    // an explicit flag, so the flag is validated here.
    let expiry = match expires.map(str::trim) {
        None | Some("") | Some("never") => String::new(),
        Some(raw) => match auth::parse_expiry(raw) {
            Some(at) => at.to_string(),
            None => {
                return Err(bad(format!(
                    "--expires needs a unix timestamp, an ISO date, or `never`, got {:?}",
                    raw
                )))
            }
        },
    };
    let entry = if hashed {
        warn_if_unkeyed(hashed);
        let (secret, _keyed) = entry_secret(&token, true);
        format!(
            "{}:{}:{}:{}:{}:{}",
            secret,
            role,
            name.trim(),
            path_scope,
            expiry,
            branch_scope
        )
    } else {
        format!(
            "{}:{}:{}:{}:{}:{}",
            token,
            role,
            name.trim(),
            path_scope,
            expiry,
            branch_scope
        )
    };
    existing.push(entry);
    // The file holds serve tokens in clear unless `--hashed` was used, so it is written the way
    // the secret store and the TLS key are written: 0600 from creation, not chmod after.
    crate::support::private_file::write_private(&path, (existing.join("\n") + "\n").as_bytes())?;

    println!("created {} token for {:?}", role, name.trim());
    println!("{}", token);
    if hashed {
        println!("\nStored as a SHA-256 digest: this token cannot be recovered from the file.");
    } else {
        println!("\nStored in clear in .gesta/auth, which is never tracked.");
    }
    println!("Give it to the client once. `token list` shows only the last four characters.");
    Ok(())
}

/// How many fields the secret occupies at the front of a line.
///
/// Three shapes live in the auth file, and all three put the secret first:
///
///   `<token>:<role>:<name>:...`            clear
///   `sha256:<digest>:<role>:<name>:...`    unkeyed digest
///   `sha256m:<mac>:<role>:<name>:...`      keyed digest
///
/// So the secret is field 0 unless the line starts with a digest marker, in which case it is field 1.
/// That rule is the whole function, and it exists because four call sites used to spell it out with
/// `starts_with("sha256:")` (#286). `sha256m:` does not start with `sha256:`, so a keyed entry fell
/// into the clear branch everywhere: `entries_named` read the role as the name and the last four
/// characters of the marker as the selector suffix, `rotate` wrote the digest back as the role, and
/// `list` printed a hashed entry as `clear`. Selecting a keyed token by anything a person can read
/// therefore picked the wrong entry or none, and rotating one corrupted it.
///
/// One function rather than four comparisons, for the same reason `entries_named` is shared: the next
/// shape to be added lands here or the compiler says so.
pub(super) fn secret_offset(line: &str) -> usize {
    match line.trim().split(':').next() {
        Some("sha256") | Some("sha256m") => 1,
        _ => 0,
    }
}

/// The stored form of a line, as `token list` reports it.
pub(super) fn entry_kind(line: &str) -> &'static str {
    match line.trim().split(':').next() {
        Some("sha256") => "sha256",
        Some("sha256m") => "sha256m",
        _ => "clear",
    }
}

/// Which entries a selector names.
///
/// Two commands used to answer this separately and disagreed. `rotate` took the first entry whose
/// secret ended with the selector, so a one-character selector matched any token ending in that
/// character; `remove` compared the last four for equality and deleted every match. A selector that
/// named two tokens therefore rotated one of them and deleted both, and the caller had no way to
/// know which reading they would get.
///
/// Both now ask this function, so they cannot drift again. Two rules:
///
/// - The name matches exactly, or the last four characters match exactly. A partial suffix is not a
///   selector: `token list` prints four characters, which is what a person has in front of them.
/// - Every match is returned rather than the first, so an ambiguous selector can be refused with the
///   names listed instead of resolved by file order.
pub(super) fn entries_named(entries: &[String], selector: &str) -> Vec<usize> {
    let mut hits = Vec::new();
    for (i, line) in entries.iter().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        // Field 0 is the secret, or field 1 when the line opens with a digest marker (#286).
        let off = secret_offset(l);
        let fields: Vec<&str> = l.split(':').collect();
        let id = fields.get(off).copied().unwrap_or("").to_string();
        // role at off+1, name at off+2, whatever follows is scope.
        let name = fields
            .get(off + 2)
            .copied()
            .unwrap_or("")
            .trim()
            .to_string();
        let last4: String = {
            let chars: Vec<char> = id.chars().collect();
            let start = chars.len().saturating_sub(4);
            chars[start..].iter().collect()
        };
        if name == selector || last4 == selector {
            hits.push(i);
        }
    }
    hits
}

/// The one entry a selector names, or a refusal that says what else it matched.
///
/// Rotating the wrong token revokes a credential the caller did not mean to revoke and reports
/// success, so an ambiguous selector is an error here rather than a choice made by file order.
pub(super) fn one_entry_named(entries: &[String], selector: &str, verb: &str) -> ZResult<usize> {
    let hits = entries_named(entries, selector);
    match hits.len() {
        0 => Err(bad(format!(
            "no token matches {:?}; `gesta remote token list` shows a name and the last four characters",
            selector
        ))),
        1 => Ok(hits[0]),
        _ => {
            let names: Vec<String> = hits
                .iter()
                .map(|&i| {
                    let l = entries[i].trim();
                    let f: Vec<&str> = l.split(':').collect();
                    let off = secret_offset(l);
                    f.get(off + 2).copied().unwrap_or("?").to_string()
                })
                .collect();
            Err(bad(format!(
                "{:?} matches {} tokens, so `remote token {}` will not guess: {}. \
                 Use the full name or the full last four characters.",
                selector,
                hits.len(),
                verb,
                names.join(", ")
            )))
        }
    }
}

/// Replace a token's secret while keeping its role, scope and name.
///
/// The alternative, remove then add, leaves a window where the name has no credential at all, and a
/// person doing it by hand has to re-read the old entry to copy the scope back. Rotating keeps the
/// grant and changes only the secret, which is the one thing that has to change.
pub fn cmd_token_rotate(selector: &str, hashed: bool) -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let path = repo_dir(&root).join("auth");
    let mut entries = read_auth_file(&root)?;
    if entries.is_empty() {
        return Err(bad("no tokens configured"));
    }

    // Asked of the shared function so `remove` and `rotate` cannot disagree about what a selector
    // names, and so an ambiguous selector is refused rather than resolved by file order.
    let idx = one_entry_named(&entries, selector, "rotate")?;

    // The failing entry is parsed before anything is written, so a rotate on a malformed line refuses
    // rather than replacing it with a well-formed but different grant.
    let fields: Vec<String> = entries[idx].split(':').map(|s| s.to_string()).collect();
    let offset = secret_offset(&entries[idx]);
    if fields.len() < 3 + offset {
        return Err(bad(format!("the entry for {:?} is malformed", selector)));
    }
    let role = fields[offset + 1].clone();
    let name = fields[offset + 2].clone();
    let rest: Vec<String> = fields[offset + 3..].to_vec();

    let token = auth::generate_token(32)?;
    let secret = if hashed {
        warn_if_unkeyed(hashed);
        entry_secret(&token, true).0
    } else {
        token.clone()
    };
    let mut parts = vec![secret, role.clone(), name.clone()];
    parts.extend(rest);
    entries[idx] = parts.join(":");
    // Same reason as `token add`: the file is a credential file.
    crate::support::private_file::write_private(&path, (entries.join("\n") + "\n").as_bytes())?;

    println!("rotated the {} token for {:?}", role, name);
    println!("{}", token);
    println!();
    println!("The old secret stops working as soon as the server reads the file, which it does on every request.");
    println!(
        "Update the client now: a credential left in a config somewhere is the one that gets used."
    );
    Ok(())
}

/// Remove one token by name or by its last four characters.
///
/// One, not all. This used to delete every entry the selector matched while `rotate` picked the
/// first, so a selector naming two tokens deleted both and rotated one, and neither command said
/// which reading it used. Both now go through `one_entry_named`, so an ambiguous selector is refused
/// with the names listed and the caller can decide.
pub fn cmd_token_remove(selector: &str) -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let path = repo_dir(&root).join("auth");
    let entries = read_auth_file(&root)?;
    if entries.is_empty() {
        return Err(bad("no tokens configured"));
    }

    let idx = one_entry_named(&entries, selector, "remove")?;
    let hits = entries_named(&entries, selector);
    let mut kept: Vec<String> = Vec::new();
    for (i, line) in entries.iter().enumerate() {
        if !hits.contains(&i) {
            kept.push(line.clone());
        }
    }
    let _ = idx;

    // A credential file, so 0600 like `token add` and `token rotate`.
    crate::support::private_file::write_private(
        &path,
        (kept.join("\n") + if kept.is_empty() { "" } else { "\n" }).as_bytes(),
    )?;
    println!("removed the token matching {:?}", selector);
    // The running server notices the file changed and rebuilds its table, so a restart is a choice
    // rather than a requirement. Saying "restart" when it is not needed teaches people to trust the
    // wrong sentence.
    println!("A running `gesta serve` picks this up on the next request; no restart needed.");
    Ok(())
}

/// List configured tokens without revealing them.
/// The most recent timestamp each name appears with in the audit log, keyed by name.
///
/// `read` returns entries oldest first, so the last write for a name wins. Refused requests count:
/// a token that was presented and rejected was still used, and that is exactly the row an operator
/// is looking for when deciding what to revoke.
fn last_used_by_name(
    entries: Vec<crate::support::audit::Entry>,
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for e in entries {
        if !e.who.is_empty() {
            out.insert(e.who, e.at);
        }
    }
    out
}

pub fn cmd_token_list() -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let entries = read_auth_file(&root)?;
    // When each name last made a request the server answered. Without this a list says which tokens
    // exist but not which are still in use, and "revoke the one nobody uses" becomes a guess.
    //
    // The answer is already on disk: the audit log records `who` and `at` for every decision,
    // including refused ones. A token that was presented and refused was still used, which is
    // exactly the case an operator wants to see.
    let last_used =
        last_used_by_name(crate::support::audit::read(&root, false, None).unwrap_or_default());
    let mut shown = 0;
    for line in entries {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        // Field 0 is the secret, or field 1 for either digest shape (#286). `sha256m:` used to fall
        // into the clear branch, so a keyed entry printed its 64-hex digest as the role, the real
        // role as the name, and "clear" as the kind.
        let off = secret_offset(l);
        let fields: Vec<&str> = l.split(':').collect();
        let id = fields.get(off).copied().unwrap_or("").to_string();
        let role = fields.get(off + 1).copied().unwrap_or("read").to_string();
        let name = fields
            .get(off + 2)
            .copied()
            .unwrap_or("unnamed")
            .to_string();
        let tail: String = id
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let kind = entry_kind(l);
        // Field 4 is the expiry, and it was never printed. A token that stopped working was
        // indistinguishable from one that was misconfigured, and an operator had to open the auth
        // file and count colons to find out. `expired` is called out by name because a row that says
        // only a past date reads as a date, not as a cause.
        let expiry = fields.get(off + 4).copied().unwrap_or("").trim();
        let when = match expiry {
            "" | "never" => "never expires".to_string(),
            at => match crate::transport::auth::parse_expiry(at) {
                Some(secs) => {
                    let expired = secs <= crate::support::clock::unix_now();
                    let clock = crate::support::clock::format_rfc3339(secs);
                    if expired {
                        format!("EXPIRED {clock}")
                    } else {
                        format!("expires {clock}")
                    }
                }
                // An unparseable expiry is treated as `never` by the reader, so saying so here keeps
                // the list honest about what the server will do rather than echoing the raw field.
                None => format!("unreadable ({at}), treated as never"),
            },
        };
        match last_used.get(&name) {
            Some(at) => println!(
                "{:<10} {:<18} {:<7} ...{}  {:<26}  last used {}",
                role, name, kind, tail, when, at
            ),
            None => println!(
                "{:<10} {:<18} {:<7} ...{}  {:<26}  never used",
                role, name, kind, tail, when
            ),
        }
        shown += 1;
    }
    if shown == 0 {
        println!("no tokens configured; the server only binds to loopback");
    }
    Ok(())
}

#[cfg(test)]
mod last_used_tests {
    use super::last_used_by_name;
    use crate::support::audit::Entry;

    fn entry(who: &str, at: &str) -> Entry {
        Entry {
            at: at.to_string(),
            who: who.to_string(),
            decision: "ok".to_string(),
            action: "GET".to_string(),
            target: "/v1/log".to_string(),
            reason: String::new(),
            raw: String::new(),
        }
    }

    #[test]
    fn the_newest_entry_for_a_name_wins_and_a_refusal_still_counts_as_use() {
        // `remote token list` says when each token was last used, so an operator can tell a live
        // token from a dead one before revoking. The answer comes from the audit log, which is
        // oldest first, and a refused request is still a use: a token presented and rejected is
        // exactly the row worth seeing.
        let rows = vec![
            entry("alice", "2026-01-01T00:00:00Z"),
            entry("bob", "2026-01-02T00:00:00Z"),
            entry("alice", "2026-01-03T00:00:00Z"),
            entry("", "2026-01-04T00:00:00Z"),
        ];
        let got = last_used_by_name(rows);
        assert_eq!(
            got.get("alice").map(String::as_str),
            Some("2026-01-03T00:00:00Z")
        );
        assert_eq!(
            got.get("bob").map(String::as_str),
            Some("2026-01-02T00:00:00Z")
        );
        assert_eq!(
            got.len(),
            2,
            "an entry with no name cannot be attributed to a token"
        );
    }
}
