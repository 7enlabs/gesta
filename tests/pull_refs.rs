//! `git pull --pulls N` fetches a remote pull head, through the real binary.

use std::process::Command;

fn sh(args: &[&str], cwd: &std::path::Path) -> std::process::Output {
    let out = Command::new(args[0])
        .args(&args[1..])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?} failed: {:?}", args, out);
    out
}

#[test]
fn a_remote_pull_head_is_fetched_as_pull_n() {
    let base = std::env::temp_dir().join(format!("gesta-pulls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("remote")).unwrap();
    std::fs::create_dir_all(base.join("work")).unwrap();
    std::fs::create_dir_all(base.join("dest")).unwrap();

    sh(&["git", "init", "--bare", "-q"], &base.join("remote"));
    sh(&["git", "init", "-q", "-b", "main"], &base.join("work"));
    std::fs::write(base.join("work/a.txt"), "main\n").unwrap();
    sh(&["git", "add", "a.txt"], &base.join("work"));
    sh(
        &[
            "git",
            "-c",
            "user.name=Z",
            "-c",
            "user.email=z@example.invalid",
            "commit",
            "-qm",
            "main",
        ],
        &base.join("work"),
    );
    sh(
        &[
            "git",
            "push",
            "-q",
            base.join("remote").to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
        &base.join("work"),
    );
    std::fs::write(base.join("work/a.txt"), "pull\n").unwrap();
    sh(
        &[
            "git",
            "-c",
            "user.name=Z",
            "-c",
            "user.email=z@example.invalid",
            "commit",
            "-qam",
            "pull",
        ],
        &base.join("work"),
    );
    sh(
        &[
            "git",
            "push",
            "-q",
            base.join("remote").to_str().unwrap(),
            "HEAD:refs/pull/7/head",
        ],
        &base.join("work"),
    );

    let bin = env!("CARGO_BIN_EXE_gesta");
    sh(&[bin, "init"], &base.join("dest"));
    let out = Command::new(bin)
        .args([
            "git",
            "pull",
            base.join("remote").to_str().unwrap(),
            "--pulls",
            "1",
        ])
        .current_dir(base.join("dest"))
        .output()
        .unwrap();
    assert!(out.status.success(), "pull: {:?}", out);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("pull/7"), "the pull head is missing: {text}");

    let _ = std::fs::remove_dir_all(&base);
}
