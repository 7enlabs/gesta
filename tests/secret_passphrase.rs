//! The passphrase floor has to hold for every `secret` command, not only `secret init`.

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

#[test]
fn a_short_passphrase_in_the_environment_is_refused_before_opening_the_store() {
    let dir = std::env::temp_dir().join(format!("gesta-secret-short-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("secrets");

    let short = Command::new(bin())
        .args(["secret", "list"])
        .current_dir(&dir)
        .env("GESTA_SECRETS_FILE", &store)
        .env("GESTA_SECRETS_PASSPHRASE", "abc")
        .output()
        .expect("gesta runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&short.stdout),
        String::from_utf8_lossy(&short.stderr)
    );
    assert!(
        !short.status.success(),
        "short passphrase succeeded: {text}"
    );
    assert!(
        text.contains("shorter than 8"),
        "the refusal must name the floor, got: {text}"
    );
    assert!(!store.exists(), "no store may be created: {text}");

    let ok = Command::new(bin())
        .args(["secret", "list"])
        .current_dir(&dir)
        .env("GESTA_SECRETS_FILE", &store)
        .env("GESTA_SECRETS_PASSPHRASE", "abcdefgh")
        .output()
        .expect("gesta runs");
    assert!(
        ok.status.success(),
        "an 8 character passphrase must still open the store: {}{}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
