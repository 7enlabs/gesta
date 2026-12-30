#![cfg(unix)]

#[test]
fn merge_removes_a_tracked_dangling_symlink() {
    let root = std::env::temp_dir().join(format!("gesta-merge-link-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let gesta = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_gesta"))
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let commit = |message: &str| {
        gesta(&["changeset", "create", message]);
        gesta(&["changeset", "commit"]);
    };
    let link = root.join("link");
    gesta(&["init"]);
    std::os::unix::fs::symlink("absent", &link).unwrap();
    commit("base");
    gesta(&["branch", "create", "feat"]);
    gesta(&["switch", "feat"]);
    std::fs::remove_file(&link).unwrap();
    commit("delete link");
    gesta(&["switch", "main"]);
    std::fs::write(root.join("mine"), "mine").unwrap();
    commit("diverge");
    gesta(&["branch", "merge", "feat"]);
    let result = std::fs::symlink_metadata(&link);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
}
