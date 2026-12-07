//! Signed tags through the real binary: a key generated with `--path`, a tag signed with it, and a
//! check that reports an unsigned tag as unsigned rather than as a bad signature.

use std::path::Path;
use std::process::{Command, Output};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("running gesta {args:?}: {e}"))
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(
        out.status.success(),
        "gesta {args:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn a_tag_can_be_signed_and_verified_with_the_key_that_signed_it() {
    let dir = std::env::temp_dir().join(format!("gesta-signed-tags-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    ok(&dir, &["init"]);
    std::fs::write(dir.join("a.txt"), "a\n").unwrap();
    let created = ok(&dir, &["changeset", "create", "base", "--commit", "--json"]);
    let changeset = created
        .split("\"id\": \"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("a changeset id in the create output")
        .to_string();

    // The key is made inside the repository, so `key generate` also records it as this
    // repository's active key - which is what `--verify` uses when `--public` is omitted.
    let key_path = dir.join("signing.key");
    let key_path = key_path.to_str().unwrap();
    let generated = ok(&dir, &["key", "generate", "--path", key_path]);
    let public = generated
        .lines()
        .find_map(|l| l.strip_prefix("public key: "))
        .expect("the public key on its own line")
        .trim()
        .to_string();
    assert_eq!(public.len(), 64, "an Ed25519 public key is 32 bytes of hex");

    let tagged = ok(&dir, &["tag", "v1.0", "--sign", "--key", key_path]);
    assert!(tagged.contains("tagged v1.0 at"), "got: {tagged}");
    assert!(
        tagged.contains(&public),
        "the signature has to name the key it was made with: {tagged}"
    );

    // Verification without --public uses the active keyring, and names the key it checked against.
    let verified = ok(&dir, &["tag", "v1.0", "--verify"]);
    assert!(verified.contains(&public), "got: {verified}");
    ok(&dir, &["tag", "v1.0", "--verify", "--public", &public]);

    // The listing says the tag is signed and by whom, in both renderings.
    let listed = ok(&dir, &["tag", "--list"]);
    assert!(listed.contains("signed by"), "got: {listed}");
    assert!(listed.contains(&public), "got: {listed}");
    let json = ok(&dir, &["tag", "--list", "--json"]);
    assert!(json.contains("\"signed\": true"), "got: {json}");
    assert!(
        json.contains(&format!("\"signer\": \"{public}\"")),
        "got: {json}"
    );
    assert!(
        json.contains(&format!("\"changeset\": \"{changeset}\"")),
        "a tag names the resolved changeset: {json}"
    );

    // An unsigned tag is a name with no claim. `--verify` has to say that, not "does not verify".
    ok(&dir, &["tag", "plain"]);
    let refused = run(&dir, &["tag", "plain", "--verify"]);
    assert!(!refused.status.success(), "an unsigned tag verified");
    let err = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        err.contains("unsigned"),
        "the refusal must say unsigned: {err}"
    );

    // And a valid but wrong key does not verify.
    let wrong = run(
        &dir,
        &["tag", "v1.0", "--verify", "--public", &"00".repeat(32)],
    );
    assert!(
        !wrong.status.success(),
        "a tag verified against a key it never saw"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
