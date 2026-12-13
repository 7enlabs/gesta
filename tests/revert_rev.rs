//! `revert` takes a revision, not only a raw id.
//!
//! `show`, `ls`, `cherry-pick`, `archive` and `merge` all resolve the same set of spellings: `HEAD`,
//! `@`, a branch, a tag, a changeset id, an id prefix. `revert` alone looked its argument up as a
//! literal id, so `gesta revert HEAD` answered `no such changeset: HEAD` in a repository where
//! `gesta show HEAD:a.txt` printed the file, and `gesta merge` accepted the same argument.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

fn repo(name: &str) -> PathBuf {
    let root = if cfg!(windows) {
        std::env::temp_dir()
    } else {
        PathBuf::from("/tmp")
    };
    let dir = root.join(format!("gesta-revert-rev-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    run(&dir, &["init"]);
    std::fs::write(dir.join("a.txt"), b"one\n").unwrap();
    run(&dir, &["commit", "-m", "one"]);
    std::fs::write(dir.join("a.txt"), b"two\n").unwrap();
    run(&dir, &["commit", "-m", "two"]);
    dir
}

fn run(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let out = Command::new(bin())
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    out
}

#[test]
fn revert_accepts_head_and_a_branch_name() {
    for spelling in ["HEAD", "main", "@"] {
        let dir = repo(&format!("form-{}", spelling.replace('@', "at")));
        let out = Command::new(bin())
            .args(["revert", spelling])
            .current_dir(&dir)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "revert {spelling}: {out:?}");
        assert!(text.contains("reverted cs"), "no id in the answer: {text}");
        let body = std::fs::read_to_string(dir.join("a.txt")).unwrap();
        assert_eq!(body, "one\n", "revert {spelling} left the wrong content");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn revert_accepts_the_prefix_log_prints() {
    let dir = repo("prefix");
    let log = Command::new(bin())
        .args(["log", "--json"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&log.stdout);
    let id = text.split("\"id\": \"").nth(1).unwrap();
    let prefix = &id[..8];
    let out = Command::new(bin())
        .args(["revert", prefix])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "revert {prefix}: {out:?}");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
    let _ = std::fs::remove_dir_all(&dir);
}
