//! `--path` accepts the spellings a shell produces: a directory with a trailing slash and an absolute
//! path inside the repository.

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

#[test]
fn trailing_slash_and_absolute_paths_name_the_same_files() {
    let dir = std::env::temp_dir().join(format!("gesta-paths-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.txt"), "a\n").unwrap();
    let init = Command::new(bin())
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(init.status.success(), "init: {:?}", init);

    let slash = Command::new(bin())
        .args(["changeset", "create", "slash", "--path", "src/", "--commit"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(slash.status.success(), "trailing slash: {:?}", slash);

    std::fs::write(dir.join("src/b.txt"), "b\n").unwrap();
    let abs = dir.join("src/b.txt");
    let absolute = Command::new(bin())
        .args([
            "changeset",
            "create",
            "abs",
            "--path",
            abs.to_str().unwrap(),
            "--commit",
        ])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(absolute.status.success(), "absolute path: {:?}", absolute);

    let ls = Command::new(bin())
        .args(["ls", "--json"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&ls.stdout);
    assert!(
        text.contains("src/a.txt") && text.contains("src/b.txt"),
        "ls: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
