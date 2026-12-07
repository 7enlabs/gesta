//! The interactive hunk picker takes one edit and leaves the other in the working tree.

use std::io::Write;
use std::process::{Command, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

#[test]
fn interactive_stash_takes_the_chosen_hunk_and_leaves_the_other() {
    let dir = std::env::temp_dir().join(format!("gesta-interactive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let init = Command::new(bin())
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(init.status.success(), "init: {:?}", init);
    let base: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    std::fs::write(dir.join("f.txt"), &base).unwrap();
    let seeded = Command::new(bin())
        .args(["changeset", "create", "base", "--commit"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(seeded.status.success(), "seed: {:?}", seeded);

    let edited = base
        .replace("line 2\n", "TWO\n")
        .replace("line 18\n", "EIGHTEEN\n");
    std::fs::write(dir.join("f.txt"), &edited).unwrap();

    let mut child = Command::new(bin())
        .args(["stash", "save", "--interactive"])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"y\nn\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "interactive: {:?}", out);

    let after = std::fs::read_to_string(dir.join("f.txt")).unwrap();
    assert!(
        after.contains("line 2\n"),
        "the chosen hunk must go back: {after}"
    );
    assert!(
        after.contains("EIGHTEEN\n"),
        "the declined hunk must stay: {after}"
    );

    let popped = Command::new(bin())
        .args(["stash", "pop"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(popped.status.success(), "pop: {:?}", popped);
    let restored = std::fs::read_to_string(dir.join("f.txt")).unwrap();
    assert!(
        restored.contains("TWO\n"),
        "pop must restore the taken hunk: {restored}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
