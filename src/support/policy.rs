//! Approval policy stored next to the store: `.gesta/policy.json`.
//!
//! Branch protection answers "may this credential write this branch"; a policy answers
//! "which changes need another person's sign-off". It applies to a branch landing and
//! to a push, protected or not. An absent file means no policy; a malformed file is
//! refused rather than ignored.

use rusqlite::Connection;
use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::path::Path;

use crate::support::error::{Code, Error};
use crate::support::json::{self, Json};
use crate::ZResult;

#[derive(Debug, Default)]
struct Policy {
    required_approvals: usize,
    owners: Vec<(String, Vec<String>)>,
    sensitive: Vec<String>,
}

const POLICY_VERSION: i64 = 1;

impl Policy {
    fn active(&self) -> bool {
        self.required_approvals > 0 || !self.owners.is_empty() || !self.sensitive.is_empty()
    }

    fn check(&self, changed: &[String], signers: &[String], actor: &str) -> ZResult<()> {
        if !self.active() {
            return Ok(());
        }
        if actor == "anonymous" {
            return Err(denied(
                "approval policy requires a named credential; this request has none",
            ));
        }
        let approvers: BTreeSet<&str> = signers
            .iter()
            .map(String::as_str)
            .filter(|s| *s != actor)
            .collect();
        let mut problems = Vec::new();
        if approvers.len() < self.required_approvals {
            let names: Vec<&str> = approvers.iter().copied().collect();
            problems.push(format!(
                "{} approval(s) required from someone other than {}, found {} ({})",
                self.required_approvals,
                actor,
                names.len(),
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            ));
        }
        if let Some(path) = changed
            .iter()
            .find(|p| self.sensitive.iter().any(|pat| glob(pat, p)))
        {
            if approvers.is_empty() {
                problems.push(format!(
                    "sensitive path {} needs an approval from someone other than {}",
                    path, actor
                ));
            }
        }
        for (pattern, owners) in &self.owners {
            let Some(path) = changed.iter().find(|p| glob(pattern, p)) else {
                continue;
            };
            if !owners
                .iter()
                .any(|owner| approvers.contains(owner.as_str()))
            {
                problems.push(format!(
                    "{} (owner rule {}) needs an approval from one of {}",
                    path,
                    pattern,
                    owners.join(", ")
                ));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(denied(format!("approval policy: {}", problems.join("; "))))
        }
    }
}

fn denied(msg: impl Into<String>) -> Box<dyn StdError> {
    Box::new(Error::new(Code::Auth, msg))
}

/// Read `<root>/.gesta/policy.json` and enforce it for the change `from..to`.
///
/// `to` names the change as a revision (a changeset id, a git commit, or a
/// branch head); the sign-offs are looked up under the changeset id it
/// resolves to. `actor` is the person pushing or landing, whose own sign-off
/// never counts. `from` is the old tip of the target; `None` means the change
/// has no known base, so every path in `to` is treated as changed.
pub fn check_repo(
    conn: &Connection,
    root: &Path,
    from: Option<&str>,
    to: &str,
    actor: &str,
) -> ZResult<()> {
    let Some(policy) = load(root)? else {
        return Ok(());
    };
    if !policy.active() {
        return Ok(());
    }
    let base = match from {
        Some(f) => crate::store::merge_base(conn, f, to)?,
        None => None,
    };
    let diffs = crate::repo::diff_revs(conn, base.as_deref(), Some(to))?;
    let changed: Vec<String> = diffs.into_iter().map(|(p, _, _)| p).collect();
    // `to` may name the change by a git commit (a branch head after `git import`)
    // while approvals name the gesta changeset id, so resolve the rev first;
    // passing the head straight to `approvers` found nothing and refused a
    // correctly approved landing forever.
    let to_id = crate::store::resolve_rev(conn, to)?
        .ok_or_else(|| crate::bad(format!("no such revision: {to}")))?;
    let signers = crate::support::approval::approvers(conn, &to_id)?;
    policy.check(&changed, &signers, actor)
}

fn load(root: &Path) -> ZResult<Option<Policy>> {
    let path = root.join(".gesta").join("policy.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crate::bad(format!("read {}: {}", path.display(), e))),
    };
    let doc = json::parse(&text).map_err(|e| crate::bad(format!("{}: {}", path.display(), e)))?;
    let Json::Obj(map) = doc else {
        return Err(crate::bad(format!(
            "{}: a policy must be a JSON object",
            path.display()
        )));
    };
    if let Some(v) = map.get("version") {
        let Json::Int(version) = v else {
            return Err(crate::bad("policy version must be integer 1"));
        };
        if *version != POLICY_VERSION {
            return Err(crate::bad(format!(
                "unsupported policy version {}; binary supports {}",
                version, POLICY_VERSION
            )));
        }
    }
    let mut policy = Policy::default();
    if let Some(v) = map.get("required_approvals") {
        let Json::Int(n) = v else {
            return Err(crate::bad(
                "policy required_approvals must be a non-negative integer",
            ));
        };
        if *n < 0 {
            return Err(crate::bad(
                "policy required_approvals must be a non-negative integer",
            ));
        }
        policy.required_approvals = *n as usize;
    }
    if let Some(v) = map.get("sensitive") {
        policy.sensitive = strings(v, "sensitive")?;
    }
    if let Some(v) = map.get("owners") {
        let Json::Obj(o) = v else {
            return Err(crate::bad(
                "policy owners must be an object of pattern -> [names]",
            ));
        };
        for (pattern, value) in o {
            let names = strings(value, "owners")?;
            if names.is_empty() {
                return Err(crate::bad(format!(
                    "policy owner rule {} must list at least one name",
                    pattern
                )));
            }
            policy.owners.push((pattern.clone(), names));
        }
    }
    Ok(Some(policy))
}

fn strings(v: &Json, field: &str) -> ZResult<Vec<String>> {
    let Json::Arr(items) = v else {
        return Err(crate::bad(format!(
            "policy {} must be an array of strings",
            field
        )));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Json::Str(s) if !s.is_empty() => out.push(s.clone()),
            _ => {
                return Err(crate::bad(format!(
                    "policy {} must be an array of strings",
                    field
                )))
            }
        }
    }
    Ok(out)
}

fn glob(pattern: &str, path: &str) -> bool {
    crate::support::paths::glob_match(pattern, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(text: &str) -> Policy {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "gesta-policy-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".gesta")).unwrap();
        std::fs::write(root.join(".gesta/policy.json"), text).unwrap();
        let p = load(&root).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        p
    }

    #[test]
    fn counts_approvers_other_than_the_author() {
        let p = policy(r#"{"required_approvals": 1}"#);
        let changed = vec!["src/a.rs".to_string()];
        let own = vec!["alice".to_string()];
        assert!(p.check(&changed, &own, "alice").is_err());
        assert!(p
            .check(&changed, &["alice".into(), "bob".into()], "alice")
            .is_ok());
    }

    #[test]
    fn owner_rule_needs_one_listed_owner() {
        let p = policy(r#"{"owners":{"src/**":["alice"],"docs/**":["alice","bob"]}}"#);
        let changed = vec!["src/a.rs".to_string()];
        assert!(p.check(&changed, &["carol".into()], "carol").is_err());
        assert!(p.check(&changed, &["alice".into()], "carol").is_ok());
        let docs = vec!["docs/x.md".to_string()];
        assert!(p.check(&docs, &["bob".into()], "carol").is_ok());
        assert!(p.check(&docs, &["carol".into()], "carol").is_err());
    }

    #[test]
    fn sensitive_path_needs_a_sign_off_even_without_a_count() {
        let p = policy(r#"{"sensitive":["src/crypto/**"]}"#);
        let changed = vec!["src/crypto/key.rs".to_string()];
        assert!(p.check(&changed, &[], "alice").is_err());
        assert!(p.check(&changed, &["bob".into()], "alice").is_ok());
        assert!(p.check(&changed, &["alice".into()], "alice").is_err());
    }

    #[test]
    fn anonymous_actor_cannot_use_policy() {
        let p = policy(r#"{"required_approvals": 1}"#);
        assert!(p
            .check(&["a".into()], &["bob".into()], "anonymous")
            .is_err());
    }

    #[test]
    fn policy_version_accepts_legacy_and_current_but_rejects_unknown() {
        assert!(load_policy_text_for_test(r#"{"required_approvals":1}"#).is_ok());
        assert!(load_policy_text_for_test(r#"{"version":1,"required_approvals":1}"#).is_ok());
        let err = load_policy_text_for_test(r#"{"version":2}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported policy version"), "{err}");
        assert!(load_policy_text_for_test(r#"{"version":"1"}"#).is_err());
    }

    fn load_policy_text_for_test(text: &str) -> ZResult<Option<Policy>> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "gesta-policy-version-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".gesta"))?;
        std::fs::write(root.join(".gesta/policy.json"), text)?;
        let result = load(&root);
        let _ = std::fs::remove_dir_all(&root);
        result
    }

    #[test]
    fn malformed_policy_is_refused() {
        let root = std::env::temp_dir().join(format!("gesta-policy-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".gesta")).unwrap();
        std::fs::write(
            root.join(".gesta/policy.json"),
            r#"{"required_approvals": -1}"#,
        )
        .unwrap();
        assert!(load(&root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
