//! The operating model: a backup is restorable on a fresh host, repositories do not share objects,
//! audit retention is a command, and an explicit expiry cannot silently become "never".

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

fn run(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .output()
        .expect("gesta runs")
}

fn ok(dir: &std::path::Path, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(
        out.status.success(),
        "{:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    ok(dir, &["init"]);
}

#[test]
fn a_backup_restores_on_a_fresh_host_and_a_second_repository_cannot_read_it() {
    let root = std::env::temp_dir().join(format!("gesta-ops-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let first = root.join("first");
    let fresh = root.join("fresh");
    let other = root.join("other");
    init(&first);
    std::fs::write(first.join("a.txt"), "restored bytes\n").unwrap();
    let made = ok(
        &first,
        &["changeset", "create", "base", "--commit", "--json"],
    );
    assert!(made.contains("\"id\""), "changeset: {made}");

    let backup = root.join("repo.backup");
    let out = Command::new(bin())
        .args(["backup", backup.to_str().unwrap()])
        .current_dir(&first)
        .env("GESTA_BACKUP_PASSPHRASE", "drill-passphrase")
        .output()
        .expect("backup runs");
    assert!(
        out.status.success(),
        "backup: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    init(&fresh);
    let out = Command::new(bin())
        .args(["restore-repo", backup.to_str().unwrap(), "--yes"])
        .current_dir(&fresh)
        .env("GESTA_BACKUP_PASSPHRASE", "drill-passphrase")
        .output()
        .expect("restore runs");
    assert!(
        out.status.success(),
        "restore: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let restored = ok(
        &fresh,
        &["mcp", "call", "gesta_read_file", "{\"path\":\"a.txt\"}"],
    );
    assert!(
        restored.contains("restored bytes"),
        "restored read: {restored}"
    );

    init(&other);
    let refused = run(
        &other,
        &["mcp", "call", "gesta_read_file", "{\"path\":\"a.txt\"}"],
    );
    assert!(
        !refused.status.success(),
        "the second repository must not inherit the first repository's objects"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn retention_removes_old_audit_lines_and_keeps_damage_visible() {
    let dir = std::env::temp_dir().join(format!("gesta-ops-audit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    init(&dir);
    let log = dir.join(".gesta/audit.log");
    std::fs::write(
        &log,
        concat!(
            "{\"at\":\"2025-01-01T00:00:00Z\",\"who\":\"old\",\"decision\":\"allowed\",\"action\":\"GET\",\"target\":\"/v1/x\",\"reason\":\"\"}\n",
            "{\"at\":\"2026-06-01T00:00:00Z\",\"who\":\"new\",\"decision\":\"no-token\",\"action\":\"GET\",\"target\":\"/v1/x\",\"reason\":\"\"}\n",
            "not a document\n"
        ),
    )
    .unwrap();
    ok(
        &dir,
        &["remote", "token", "audit", "--prune-before", "2026-01-01"],
    );
    let left = std::fs::read_to_string(&log).unwrap();
    assert!(!left.contains("\"old\""), "old event survived: {left}");
    assert!(left.contains("\"new\""), "new event was removed: {left}");
    assert!(
        left.contains("not a document"),
        "damaged line was hidden: {left}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_explicit_expiry_is_stored_and_a_typo_is_refused() {
    let dir = std::env::temp_dir().join(format!("gesta-ops-expiry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    init(&dir);
    ok(
        &dir,
        &[
            "remote",
            "token",
            "add",
            "write",
            "agent",
            "--expires",
            "2020-01-01",
        ],
    );
    let auth = std::fs::read_to_string(dir.join(".gesta/auth")).unwrap();
    let line = auth.lines().find(|l| l.contains(":agent:")).expect("entry");
    let expiry = line.split(':').nth(4).expect("expiry field");
    assert!(!expiry.is_empty(), "expiry was dropped: {line}");
    assert!(
        expiry.parse::<i64>().is_ok(),
        "expiry is a timestamp: {line}"
    );

    let refused = run(
        &dir,
        &[
            "remote",
            "token",
            "add",
            "write",
            "typo",
            "--expires",
            "not-a-date",
        ],
    );
    assert!(
        !refused.status.success(),
        "a typo must not create a token that never expires"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
