//! An explicit --path can reach a convention directory without turning on the whole tree.

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

#[test]
fn an_explicit_convention_path_is_committed_and_other_conventions_stay_out() {
    let dir = std::env::temp_dir().join(format!("gesta-convention-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::create_dir_all(dir.join("target")).unwrap();
    std::fs::write(dir.join("build/Makefile"), "real source\n").unwrap();
    std::fs::write(dir.join("target/generated.txt"), "generated\n").unwrap();

    let init = Command::new(bin())
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(init.status.success(), "init: {:?}", init);

    let made = Command::new(bin())
        .args([
            "changeset",
            "create",
            "build file",
            "--path",
            "build/Makefile",
            "--commit",
        ])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(made.status.success(), "create: {:?}", made);

    let ls = Command::new(bin())
        .args(["ls", "--json"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&ls.stdout);
    assert!(
        text.contains("build/Makefile"),
        "missing explicit path: {text}"
    );
    assert!(
        !text.contains("target/generated.txt"),
        "an unrelated convention directory was committed: {text}"
    );

    let status = Command::new(bin())
        .arg("status")
        .current_dir(&dir)
        .output()
        .unwrap();
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(
        !status_text.contains("deleted ("),
        "a tracked convention file was reported deleted: {status_text}"
    );
    assert!(
        status_text.contains("working tree clean"),
        "status is not clean: {status_text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
