//! A conflicted merge can be resolved region by region and lands with two parents.

use std::io::Write;
use std::process::{Command, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

fn run(args: &[&str], dir: &std::path::Path) -> std::process::Output {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

#[test]
fn resolve_takes_theirs_and_lands_a_merge_changeset() {
    let dir = std::env::temp_dir().join(format!("gesta-resolve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(run(&["init"], &dir).status.success());
    std::fs::write(dir.join("f.txt"), "base\n").unwrap();
    assert!(run(&["changeset", "create", "base", "--commit"], &dir)
        .status
        .success());
    assert!(run(&["branch", "create", "feat"], &dir).status.success());
    assert!(run(&["switch", "feat"], &dir).status.success());
    std::fs::write(dir.join("f.txt"), "feat\n").unwrap();
    assert!(run(&["changeset", "create", "feat", "--commit"], &dir)
        .status
        .success());
    assert!(run(&["switch", "main"], &dir).status.success());
    std::fs::write(dir.join("f.txt"), "main\n").unwrap();
    assert!(run(&["changeset", "create", "main", "--commit"], &dir)
        .status
        .success());

    let mut child = Command::new(bin())
        .args(["resolve", "feat", "--target", "main"])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"t\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "resolve: {:?}", out);
    assert_eq!(
        std::fs::read_to_string(dir.join("f.txt")).unwrap(),
        "feat\n"
    );

    let log = run(&["log", "--json"], &dir);
    assert!(log.status.success());
    assert!(String::from_utf8_lossy(&log.stdout).contains("merge feat into main"));
    let _ = std::fs::remove_dir_all(&dir);
}
