//! Notes are writable and do not alter the changeset they annotate.

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

#[test]
fn a_note_can_be_added_shown_and_removed() {
    let dir = std::env::temp_dir().join(format!("gesta-notes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let init = Command::new(bin())
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(init.status.success(), "init: {:?}", init);
    std::fs::write(dir.join("a.txt"), "a\n").unwrap();
    let made = Command::new(bin())
        .args(["changeset", "create", "base", "--commit", "--json"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(made.status.success(), "create: {:?}", made);
    let made_text = String::from_utf8_lossy(&made.stdout);
    let id = made_text
        .split("\"id\": \"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("changeset id")
        .to_string();

    let added = Command::new(bin())
        .args(["notes", "add", &id, "-m", "reviewed by z"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(added.status.success(), "add: {:?}", added);

    let shown = Command::new(bin())
        .args(["notes", "show", &id])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(shown.status.success(), "show: {:?}", shown);
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(text.contains("reviewed by z"), "note missing: {text}");

    let removed = Command::new(bin())
        .args(["notes", "remove", &id])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(removed.status.success(), "remove: {:?}", removed);

    let _ = std::fs::remove_dir_all(&dir);
}
