//! The global `--quiet` contract, exercised through the real binary.

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

#[test]
fn quiet_suppresses_stdout_and_keeps_the_exit_code() {
    let dir = std::env::temp_dir().join(format!("gesta-quiet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let init = Command::new(bin())
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(init.status.success(), "init failed: {:?}", init);

    let loud = Command::new(bin())
        .arg("status")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(loud.status.success(), "status failed: {:?}", loud);
    assert!(!loud.stdout.is_empty(), "status must have a human answer");

    let quiet = Command::new(bin())
        .args(["status", "--quiet"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(quiet.status.success(), "quiet status failed: {:?}", quiet);
    assert!(quiet.stdout.is_empty(), "quiet leaked stdout: {:?}", quiet);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quiet_and_json_are_refused_with_one_document() {
    let out = Command::new(bin())
        .args(["status", "--quiet", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("{\"schema\":"), "not a document: {text}");
    assert!(text.contains("cannot be used with"), "wrong error: {text}");
}

#[test]
fn a_value_after_the_terminator_does_not_silence_the_command() {
    let dir = std::env::temp_dir().join(format!("gesta-quiet-value-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let init = Command::new(bin())
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(init.status.success(), "init: {:?}", init);
    std::fs::write(dir.join("note.txt"), "a line with --quiet inside\n").unwrap();
    let commit = Command::new(bin())
        .args(["changeset", "create", "first", "--commit"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(commit.status.success(), "commit: {:?}", commit);

    let out = Command::new(bin())
        .args(["grep", "--", "--quiet"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "grep: {:?}", out);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("note.txt"),
        "the pattern was not searched: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
