//! End-to-end: a large binary edited twice through the real `gesta commit` path.
//!
//! The unit tests in `store::tests` call the store directly. This one drives the binary the way a
//! user does, then reads the committed bytes back through `gesta show --json`, because a delta
//! chunk that the write path stores but the read path cannot resolve is worse than no delta.

fn base64_decode(s: &str) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match T.iter().position(|&c| c == b) {
            Some(v) => v as u32,
            None => continue,
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

#[test]
fn a_large_binary_commit_chain_round_trips_through_show() {
    let root = std::env::temp_dir().join(format!("gesta-chunk-delta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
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
        out
    };
    gesta(&["init"]);

    // 200 KiB of deterministic pseudo-random bytes: incompressible, so the only thing that can
    // make the second commit cheap is sharing bytes with the first.
    let mut v1 = vec![0u8; 200 * 1024];
    let mut x: u64 = 0x1234_5678_9abc_def0;
    for b in v1.iter_mut() {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (x >> 33) as u8;
    }
    std::fs::write(root.join("big.bin"), &v1).unwrap();
    gesta(&["changeset", "create", "v1", "--commit"]);

    let mut v2 = v1.clone();
    for b in &mut v2[50_000..50_100] {
        *b ^= 0xff;
    }
    std::fs::write(root.join("big.bin"), &v2).unwrap();
    gesta(&["changeset", "create", "v2", "--commit"]);

    let out = gesta(&["show", "main:big.bin", "--json"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let key = "\"content_base64\": \"";
    let start = text.find(key).expect("show --json names the content") + key.len();
    let end = start + text[start..].find('"').unwrap();
    let got = base64_decode(&text[start..end]);
    assert_eq!(
        got.len(),
        v2.len(),
        "the second version must read back whole"
    );
    assert_eq!(
        got, v2,
        "the delta chunk must resolve to the exact bytes committed"
    );

    gesta(&["fsck", "--verify"]);

    // The second version must not cost another whole copy: the store stays under 1.6x one version.
    let mut total = 0u64;
    for entry in std::fs::read_dir(root.join(".gesta")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            total += entry.metadata().unwrap().len();
        }
    }
    assert!(
        total < (v1.len() as u64) * 8 / 5,
        "two versions of a 200 KiB binary stored {total} bytes; a delta chunk should keep it near one copy"
    );

    let _ = std::fs::remove_dir_all(&root);
}
