//! `secret set` reads its value from the terminal; a piped stdin must be refused, not half-read.

use std::io::Write;
use std::process::{Command, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

#[test]
fn secret_set_refuses_a_piped_stdin_without_running_stty() {
    let dir = std::env::temp_dir().join(format!("gesta-secret-set-pipe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("secrets");

    let mut child = Command::new(bin())
        .args(["secret", "set", "foo"])
        .current_dir(&dir)
        .env("GESTA_SECRETS_FILE", &store)
        .env("GESTA_SECRETS_PASSPHRASE", "abcdefgh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("gesta runs");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"bar\n")
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "piped stdin was accepted: {text}");
    assert!(
        text.contains("terminal"),
        "refusal must name the terminal: {text}"
    );
    assert!(!text.contains("stty"), "stty error leaked: {text}");
    assert!(!store.exists(), "no store may be written: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}
