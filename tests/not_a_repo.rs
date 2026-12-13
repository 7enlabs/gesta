//! A `.gesta` directory is not a repository unless it holds a database with bytes in it.
//!
//! `~/.gesta` is where the signing key lives. Before this test existed, discovery accepted any
//! `.gesta` directory as a repository root, so every directory under $HOME looked like it belonged to
//! one: `status` opened `~/.gesta/gesta.db`, created it empty, and answered `no such table:
//! repo_state`. The same shape appears in a real repository after an interrupted init, and there the
//! answer is `gesta init`, which repairs the store rather than reporting `already a repository`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

fn base(name: &str) -> PathBuf {
    // `/tmp`, not `temp_dir()`: TMPDIR on this machine points inside a home directory, and the point
    // of the test is that a `.gesta` key directory in an ancestor must not turn its children into a
    // repository. A base under that home would make the assertion depend on the host instead.
    let root = if cfg!(windows) {
        std::env::temp_dir()
    } else {
        PathBuf::from("/tmp")
    };
    let dir = root.join(format!("gesta-not-a-repo-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(dir: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap()
}

#[test]
fn a_key_directory_in_home_does_not_make_home_a_repository() {
    let root = base("home-key");
    let home = root.join("home");
    let project = home.join("project");
    std::fs::create_dir_all(home.join(".gesta")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(home.join(".gesta/signing.key"), b"not a database").unwrap();

    let out = run(&project, &home, &["status"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "status: {out:?}");
    assert!(
        stderr.contains("not a repository"),
        "the key directory was taken for a repository: {stderr}"
    );
    assert!(
        !home.join(".gesta/gesta.db").exists(),
        "a failed lookup created a database in the home directory"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_empty_store_is_repaired_by_init() {
    let root = base("empty-store");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    std::fs::write(root.join(".gesta/gesta.db"), b"").unwrap();

    let status = run(&root, &home, &["status"]);
    let stderr = String::from_utf8_lossy(&status.stderr);
    assert_eq!(status.status.code(), Some(1), "status: {status:?}");
    assert!(
        stderr.contains("not a repository"),
        "wrong refusal: {stderr}"
    );

    let init = run(&root, &home, &["init"]);
    let text = String::from_utf8_lossy(&init.stdout);
    assert!(init.status.success(), "init: {init:?}");
    assert!(
        text.contains("repaired an empty repository"),
        "init said: {text}"
    );

    let after = run(&root, &home, &["status"]);
    assert!(after.status.success(), "status after repair: {after:?}");
    let _ = std::fs::remove_dir_all(&root);
}
