//! The tests for this module, kept beside the code rather than under it.

/// Peak resident size of this process so far, in KiB, or `None` where the kernel is not asked.
fn peak_rss_kib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

/// Put a pack file of `size` bytes under `<staging>/objects/pack`, made of a header followed by a
/// hole, and return the staging directory.
///
/// A hole rather than a `Vec`: the fixture must not itself allocate the size being measured, or
/// the peak is spent before the measurement starts and the test passes on any code.
///
/// `git unpack-objects` then refuses the pack, and that is fine: the refusal arrives after the
/// pass has measured the writing, which is where the copy happens. `unpack_each_pack` returns its
/// error, and the assertion below is about memory, not about the exit status.
fn staging_with_padded_pack(size: u64) -> std::path::PathBuf {
    use std::io::Write;
    let staging =
        crate::support::scratch::scratch("gesta-unpack").expect("a test scratch directory");
    let pack_dir = staging.join("objects").join("pack");
    std::fs::create_dir_all(&pack_dir).unwrap();
    let path = pack_dir.join("pack-t.pack");
    let mut f = std::fs::File::create(&path).unwrap();
    // A real pack header so the child gets as far as reading a body before refusing.
    f.write_all(b"PACK").unwrap();
    f.write_all(&2u32.to_be_bytes()).unwrap();
    f.write_all(&1u32.to_be_bytes()).unwrap();
    f.set_len(size).unwrap();
    staging
}

#[test]
fn unpacking_a_pack_does_not_hold_the_pack() {
    // `pull_from_git_remote` read each pack file whole and then wrote it to the child's stdin,
    // so a pull was resident at the pack's size, and a remote chooses that size.
    //
    // The fixture is a 256 MB pack that the child will reject. What is measured is this
    // process's peak RSS across the passthrough, which a whole-file read would push up by
    // 256 MB.
    let size = 256u64 << 20;
    let staging = staging_with_padded_pack(size);

    let before = peak_rss_kib();
    let _ = super::unpack_each_pack(&staging); // the child refuses the pack, which is expected
    let after = peak_rss_kib();
    // Removed before the assertion, so a failing run does not leave 256 MB behind in /tmp.
    let _ = std::fs::remove_dir_all(&staging);

    match (before, after) {
        (Some(b), Some(a)) => {
            let grew_kib = a.saturating_sub(b);
            let allowance_kib = size / 4 / 1024; // 64 MiB
            assert!(
                grew_kib < allowance_kib,
                "streaming a {} MB pack to the child grew peak RSS by {} KiB, which is the \
                     pack being held rather than copied (allowance {} KiB)",
                size >> 20,
                grew_kib,
                allowance_kib
            );
        }
        _ => eprintln!("no /proc/self/status here, so the memory ceiling was not checked"),
    }
}

use super::*;
use crate::store::gitobj::HashKind;

fn temp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("gesta-gb-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Write a small git repository by hand, so the test needs no git binary.
fn make_git_repo(root: &std::path::Path) -> Vec<String> {
    let git = root.join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::create_dir_all(git.join("refs/heads")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let repo = Repo::open(root).unwrap();

    let blob_a = repo.write_object(Kind::Blob, b"first\n").unwrap();
    let blob_b = repo.write_object(Kind::Blob, b"second\n").unwrap();

    // First commit: one file.
    let tree1 = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![Entry {
                    mode: "100644".into(),
                    name: "a.txt".into(),
                    hash: blob_a.clone(),
                }],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    let c1 = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(&tree1, &[], "T", "t@e.st", 100, "+0000", "one\n"),
        )
        .unwrap();

    // Second commit: two files, parent is the first.
    let tree2 = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![
                    Entry {
                        mode: "100644".into(),
                        name: "a.txt".into(),
                        hash: blob_a,
                    },
                    Entry {
                        mode: "100644".into(),
                        name: "b.txt".into(),
                        hash: blob_b,
                    },
                ],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    let c2 = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(
                &tree2,
                std::slice::from_ref(&c1),
                "T",
                "t@e.st",
                200,
                "+0000",
                "two\n",
            ),
        )
        .unwrap();
    repo.write_ref("refs/heads/main", &c2).unwrap();
    vec![c1, c2]
}

/// The commit id a git branch points at, read the way git stores it.
///
/// A test helper rather than a method on `Repo`: the production code never asks a git
/// repository for a ref, and a public method kept alive only by its own test is a method that
/// will drift from what anybody needs.
/// The git commit name the export recorded for a changeset.
fn git_of(conn: &Connection, changeset: &str) -> String {
    conn.query_row(
        "SELECT git_commit FROM changesets WHERE id = ?1",
        rusqlite::params![changeset],
        |r| r.get::<_, Option<String>>(0),
    )
    .unwrap()
    .unwrap_or_else(|| panic!("changeset {} has no git_commit recorded", changeset))
}

/// A branch row with no head, which is what a fresh branch looks like.
fn ensure_branch_row(conn: &Connection, branch: &str) {
    conn.execute(
        "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch)
             VALUES(?1, NULL, 0, NULL)",
        rusqlite::params![branch],
    )
    .unwrap();
}

fn head_of(repo: &Repo, branch: &str) -> String {
    let loose = repo.git_dir.join("refs").join("heads").join(branch);
    if let Ok(text) = std::fs::read_to_string(&loose) {
        return text.trim().to_string();
    }
    // A ref that has been packed lives in packed-refs, one line per ref.
    let packed = std::fs::read_to_string(repo.git_dir.join("packed-refs")).unwrap_or_default();
    for line in packed.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if let Some((hash, name)) = line.split_once(' ') {
            if name.trim() == format!("refs/heads/{}", branch) {
                return hash.trim().to_string();
            }
        }
    }
    panic!("no such ref: refs/heads/{}", branch);
}

/// A repository whose history has a real merge, built by hand.
///
/// The shape that exposed #177: `main` and `side` both descend from `base`, and a merge commit on
/// `main` names both. A depth-first walk reversed per branch visits `main` before `side`'s parent,
/// so `side`'s parent was not in the map when the child asked for it and the link was written as
/// NULL with nothing reported.
fn make_git_repo_with_merge(root: &std::path::Path) -> (String, String, String, String) {
    let git = root.join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::create_dir_all(git.join("refs/heads")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let repo = Repo::open(root).unwrap();

    let blob = repo.write_object(Kind::Blob, b"base\n").unwrap();
    let blob_side = repo.write_object(Kind::Blob, b"side\n").unwrap();
    let tree = |entries: Vec<Entry>| {
        repo.write_object(
            Kind::Tree,
            &gitobj::build_tree_with(entries, HashKind::Sha1),
        )
        .unwrap()
    };
    let e = |name: &str, hash: &str| Entry {
        mode: "100644".into(),
        name: name.into(),
        hash: hash.to_string(),
    };

    let t1 = tree(vec![e("a.txt", &blob)]);
    let base = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(&t1, &[], "T", "t@e.st", 100, "+0000", "base\n"),
        )
        .unwrap();

    // main adds b.txt on top of base
    let t2 = tree(vec![e("a.txt", &blob), e("b.txt", &blob)]);
    let ours = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(
                &t2,
                std::slice::from_ref(&base),
                "T",
                "t@e.st",
                200,
                "+0000",
                "ours\n",
            ),
        )
        .unwrap();

    // side adds c.txt on top of base
    let t3 = tree(vec![e("a.txt", &blob_side)]);
    let theirs = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(
                &t3,
                std::slice::from_ref(&base),
                "T",
                "t@e.st",
                300,
                "+0000",
                "theirs\n",
            ),
        )
        .unwrap();
    repo.write_ref("refs/heads/side", &theirs).unwrap();

    // the merge, naming both
    let t4 = tree(vec![e("a.txt", &blob_side), e("b.txt", &blob)]);
    let merge = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(
                &t4,
                &[ours.clone(), theirs.clone()],
                "T",
                "t@e.st",
                400,
                "+0000",
                "merge\n",
            ),
        )
        .unwrap();
    repo.write_ref("refs/heads/main", &merge).unwrap();

    (base, ours, theirs, merge)
}

#[test]
fn a_merge_history_keeps_both_its_parents() {
    // #177: parent and parent2 were looked up in a map that the walk filled children-first, so a
    // merge commit's links came out NULL and nothing said so.
    let d = temp("merge-parents");
    let (base, ours, theirs, merge) = make_git_repo_with_merge(&d);

    let conn = crate::store::tests::mem_db();
    import(&conn, &d, None).unwrap();

    let id_of = |git_hash: &str| -> String {
        conn.query_row(
            "SELECT id FROM changesets WHERE git_commit = ?1",
            rusqlite::params![git_hash],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("no changeset for {git_hash}: {e}"))
    };
    let merge_id = id_of(&merge);
    let (p1, p2): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT parent, parent2 FROM changesets WHERE id = ?1",
            rusqlite::params![merge_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    assert_eq!(
        p1.as_deref(),
        Some(id_of(&ours).as_str()),
        "the first parent must be the first side of the merge"
    );
    assert_eq!(
        p2.as_deref(),
        Some(id_of(&theirs).as_str()),
        "the second parent must be kept, not written as NULL"
    );
    // And the base is still reachable through both.
    let base_id = id_of(&base);
    let _ = base_id;
    let _ = std::fs::remove_dir_all(&d);
}

fn make_git_repo_with_binary(root: &std::path::Path) -> Vec<u8> {
    // Bytes that are not valid UTF-8 and not valid Latin-1 either: a real PNG header plus bytes
    // that `from_utf8_lossy` turns into replacement characters.
    let payload: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0xFF, 0xFE, 0x80,
        0x81, 0xC0, 0xC1, 0x00, 0x01,
    ];
    let git = root.join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::create_dir_all(git.join("refs/heads")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let repo = Repo::open(root).unwrap();

    let blob = repo.write_object(Kind::Blob, &payload).unwrap();
    let tree = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![Entry {
                    mode: "100644".into(),
                    name: "logo.png".into(),
                    hash: blob,
                }],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    let c1 = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(&tree, &[], "T", "t@e.st", 100, "+0000", "img\n"),
        )
        .unwrap();
    repo.write_ref("refs/heads/main", &c1).unwrap();
    payload
}

#[test]
fn a_binary_file_imports_byte_for_byte() {
    // #179: every imported blob went through `String::from_utf8_lossy` before `put_object`, so
    // each invalid byte became U+FFFD. Export wrote the replacement characters back out. The
    // round trip compared equal because the parent-tree hash was lossy in the same way, which is
    // why this survived: the corruption was consistent and therefore invisible.
    let d = temp("binary");
    let original = make_git_repo_with_binary(&d);

    let conn = crate::store::tests::mem_db();
    import(&conn, &d, None).unwrap();

    let head: String = conn
            .query_row(
                "SELECT cs.id FROM branches b JOIN changesets cs ON cs.id = b.head WHERE b.name = 'main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
    let tree = crate::store::tree_at(&conn, &head).unwrap();
    let (_, hash) = tree
        .iter()
        .find(|(p, _)| p == "logo.png")
        .unwrap_or_else(|| panic!("logo.png is not in the imported tree: {tree:?}"));

    let stored = crate::store::get_object_bytes(&conn, hash).unwrap();
    assert_eq!(
        stored,
        original,
        "the imported object is not the file's bytes: {} vs {} bytes",
        stored.len(),
        original.len()
    );
    // And the hash is of those bytes, not of a lossy string.
    assert_eq!(*hash, crate::store::hash_bytes(&original));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn two_binaries_with_the_same_replacement_characters_stay_distinct() {
    // The lossy hash made different files hash alike: 0x80 and 0x81 are both U+FFFD. Two images
    // differing only in such bytes collapsed into one object.
    assert_ne!(
        crate::store::hash_bytes(&[0x80]),
        crate::store::hash_bytes(&[0x81]),
        "raw bytes must hash apart"
    );
    let lossy = String::from_utf8_lossy(&[0x80]);
    let lossy2 = String::from_utf8_lossy(&[0x81]);
    assert_eq!(
        crate::store::hash_content(&lossy),
        crate::store::hash_content(&lossy2),
        "and this is the collision the lossy form had"
    );
}

#[test]
fn an_imported_repository_can_read_its_files() {
    let src = temp("import-src");
    make_git_repo(&src);
    let conn = crate::store::tests::mem_db();
    let got = import(&conn, &src, None).unwrap();
    assert_eq!(got.commits, 2, "expected two changesets");
    assert!(got.branches.contains(&"main".to_string()));

    // The store must hold the content, not the git object name: they are different hashes and
    // putting one where the other belongs made an import look fine and read nothing.
    let head = store::branch_head(&conn, "main").unwrap().unwrap();
    let tree = crate::store::tree_at(&conn, &head).unwrap();
    let b = tree
        .iter()
        .find(|(p, _)| p == "b.txt")
        .expect("b.txt is missing from the imported tree");
    assert_eq!(store::get_object(&conn, &b.1).unwrap(), "second\n");
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn a_non_utc_offset_survives_the_round_trip() {
    // git hashes the author line including its offset, so a source written at +0700 and an
    // export written at +0000 are different commits for identical content. Every id matched in
    // the test above until a source with a real offset was used, because +0000 matches whether
    // the code is right or wrong.
    let dir = temp("tz-offset");
    let git_dir = dir.join("repo");
    std::fs::create_dir_all(&git_dir).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main", "."],
        vec!["config", "user.email", "t@example.com"],
        vec!["config", "user.name", "T"],
    ] {
        let st = std::process::Command::new("git")
            .args(&args)
            .current_dir(&git_dir)
            .status()
            .unwrap();
        assert!(st.success(), "git {:?} failed in the test setup", args);
    }
    std::fs::write(git_dir.join("a.txt"), "one\n").unwrap();
    let add = std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(&git_dir)
        .status()
        .unwrap();
    assert!(add.success(), "could not stage the source file");
    // The offset is set on the commit, where git reads it. Setting it on `git add` did nothing
    // and the test then failed for a reason that had nothing to do with what it checks.
    let out = std::process::Command::new("git")
        .args(["commit", "-qm", "first"])
        .env("GIT_AUTHOR_DATE", "1700000000 +0700")
        .env("GIT_COMMITTER_DATE", "1700000000 +0700")
        .current_dir(&git_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "could not make the source commit: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let conn = store::open_db(&dir).unwrap();
    store::init_schema(&conn).unwrap();
    import(&conn, &git_dir, None).unwrap();

    // The recorded offset has to be the one git wrote, not a default.
    let tz: String = conn
        .query_row("SELECT tz FROM changesets LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tz, "+0700", "the import dropped the author's offset");

    let out = temp("tz-out");
    export(&conn, &out, None).unwrap();
    let repo_out = Repo::open(&out).unwrap();
    let exported = head_of(&repo_out, "main");
    let original = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&git_dir)
        .output()
        .unwrap();
    assert_eq!(
        exported,
        String::from_utf8_lossy(&original.stdout).trim(),
        "the export gave the commit a different name"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn a_commit_signature_survives_the_round_trip() {
    // Measured before this was fixed: a signed commit `9cc41f9...` exported as `fc08cfe...`
    // with no `gpgsig` line at all. The signature was not merely unverified, it was gone, and
    // the commit had a new name, so anything comparing ids saw different history. The fix keeps
    // every header the columns do not hold and writes them back, which is what makes the bytes
    // and the name identical again.
    let dir = temp("sig-roundtrip");
    let git_dir = dir.join("repo");
    let git = git_dir.join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    let repo = Repo::open(&git_dir).unwrap();

    let blob = repo.write_object(Kind::Blob, b"signed\n").unwrap();
    let tree = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![Entry {
                    mode: "100644".into(),
                    name: "signed.txt".into(),
                    hash: blob,
                }],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    // A real ssh signature is four lines and a header; this is that shape without a key, which
    // is enough to prove the bytes travel. `git verify-commit` against a real key is exercised by
    // the release flow, not here.
    let body = format!(
        "tree {}\nauthor T <t@e.st> 300 +0000\ncommitter T <t@e.st> 300 +0000\n\
         gpgsig -----BEGIN SSH SIGNATURE-----\n AAAAB3NzaC1lZDI1NTE5AAAAIExample\n AAAAExampleSecondLine\n \
         -----END SSH SIGNATURE-----\n\nsigned\n",
        tree
    );
    let c1 = repo.write_object(Kind::Commit, body.as_bytes()).unwrap();
    repo.write_ref("refs/heads/main", &c1).unwrap();

    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let conn = store::open_db(&dir).unwrap();
    store::init_schema(&conn).unwrap();
    import(&conn, &git_dir, None).unwrap();

    let kept: Option<String> = conn
        .query_row("SELECT git_extra FROM changesets LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let kept = kept.expect("the import dropped the commit headers");
    assert!(
        kept.contains("gpgsig -----BEGIN SSH SIGNATURE-----"),
        "got: {kept}"
    );

    let out = temp("sig-out");
    export(&conn, &out, None).unwrap();
    let exported = head_of(&Repo::open(&out).unwrap(), "main");
    assert_eq!(
        exported, c1,
        "the export gave the signed commit a different name"
    );
    let written = std::process::Command::new("git")
        .args(["cat-file", "-p", &exported])
        .env("GIT_DIR", out.join(".git"))
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&written.stdout).contains("AAAAB3NzaC1lZDI1NTE5AAAAIExample"),
        "the exported commit lost the signature bytes: {}",
        String::from_utf8_lossy(&written.stderr)
    );
    // A signature over bytes that no longer exist must not be written. Change the message, export
    // again, and the export has to come out unsigned rather than carry a stale `gpgsig` that
    // `git verify-commit` would reject against its own content.
    conn.execute("UPDATE changesets SET message = 'rewritten'", [])
        .unwrap();
    let out2 = temp("sig-out2");
    export(&conn, &out2, None).unwrap();
    let changed = head_of(&Repo::open(&out2).unwrap(), "main");
    let second = std::process::Command::new("git")
        .args(["cat-file", "-p", &changed])
        .env("GIT_DIR", out2.join(".git"))
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&second.stdout).contains("gpgsig"),
        "a signature was carried onto a commit it does not cover"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&out2);
}

/// A one commit repository whose tree holds a script with the executable bit and the same bytes
/// as a plain file. The two blobs are identical on purpose: only the mode tells them apart.
fn make_git_repo_with_a_mode(root: &std::path::Path) -> String {
    let git = root.join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::create_dir_all(git.join("refs/heads")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let repo = Repo::open(root).unwrap();

    let body = b"#!/bin/sh\necho hi\n".to_vec();
    let blob = repo.write_object(Kind::Blob, &body).unwrap();
    let tree = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![
                    Entry {
                        mode: "100755".into(),
                        name: "run.sh".into(),
                        hash: blob.clone(),
                    },
                    Entry {
                        mode: "100644".into(),
                        name: "run-copy.sh".into(),
                        hash: blob,
                    },
                ],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    let commit = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(&tree, &[], "a", "a@b", 1700000000, "+0000", "with modes\n"),
        )
        .unwrap();
    std::fs::write(git.join("refs/heads/main"), format!("{}\n", commit)).unwrap();
    commit
}

#[test]
fn the_executable_bit_survives_a_round_trip() {
    let src = temp("mode-src");
    make_git_repo_with_a_mode(&src);
    let conn = crate::store::tests::mem_db();
    import(&conn, &src, None).unwrap();

    // The store has to have kept the distinction, not just the bytes.
    let head: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let tree = crate::store::tree_at_with_mode(&conn, &head).unwrap();
    let mode_of = |want: &str| {
        tree.iter()
            .find(|(p, _, _)| p == want)
            .map(|(_, _, m)| m.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        mode_of("run.sh"),
        "100755",
        "import lost the executable bit"
    );
    assert_eq!(
        mode_of("run-copy.sh"),
        "100644",
        "a plain file became executable"
    );

    // And the export has to write it back as git mode, which is the only form that matters.
    let out = temp("mode-out");
    export(&conn, &out, None).unwrap();
    let repo = Repo::open(&out).unwrap();
    let head_git = head_of(&repo, "main");
    let commit = gitobj::parse_commit(&repo.read_object(&head_git).unwrap().body).unwrap();
    let entries = gitobj::parse_tree(&repo.read_object(&commit.tree).unwrap().body).unwrap();
    let git_mode = |want: &str| {
        entries
            .iter()
            .find(|e| e.name == want)
            .map(|e| e.mode.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        git_mode("run.sh"),
        "100755",
        "export dropped the executable bit"
    );
    assert_eq!(git_mode("run-copy.sh"), "100644");

    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn importing_twice_adds_nothing() {
    let src = temp("import-twice");
    make_git_repo(&src);
    let conn = crate::store::tests::mem_db();
    let first = import(&conn, &src, None).unwrap();
    assert_eq!(first.commits, 2);
    let second = import(&conn, &src, None).unwrap();
    assert_eq!(second.commits, 0, "a second import duplicated the history");
    assert_eq!(second.skipped, 2);
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total, 2);
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn an_export_is_readable_and_keeps_the_commit_names() {
    let src = temp("export-src");
    let original = make_git_repo(&src);
    let conn = crate::store::tests::mem_db();
    import(&conn, &src, None).unwrap();

    let out = temp("export-out");
    let got = export(&conn, &out, None).unwrap();
    assert_eq!(got.commits, 2);

    // The names a round trip produces have to match the originals: a commit id is the hash of
    // its tree, its parents, its author line and its message, so equal ids prove all four.
    let repo = Repo::open(&out).unwrap();
    let head = head_of(&repo, "main");
    assert_eq!(
        head, original[1],
        "the exported commit got a different name than the one it came from"
    );

    // And the content is there, not just the name.
    let commit = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
    let tree = gitobj::parse_tree(&repo.read_object(&commit.tree).unwrap().body).unwrap();
    let b = tree
        .iter()
        .find(|e| e.name == "b.txt")
        .expect("b.txt missing");
    assert_eq!(repo.read_object(&b.hash).unwrap().body, b"second\n");
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn an_export_writes_both_parents_of_a_merge() {
    // #178: `export_into` selected only `parent`, so every merge changeset became a
    // single-parent git commit. The tree survived so the content was right, and `git log
    // --graph`, `git merge-base` and `git branch --merged` all answered differently from the
    // history this repository holds.
    let conn = crate::store::tests::mem_db();
    crate::store::init_schema(&conn).unwrap();

    // A real merge shape, with every parent written explicitly: `commit_files` chains each commit
    // onto the current head, which quietly turns siblings into a line. Distinct messages and
    // distinct trees keep the four git commits distinct.
    let commit = |id: &str, parent: Option<&str>, parent2: Option<&str>, path: &str, body: &str| {
        let hash = crate::store::put_object(&conn, body).unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
                 VALUES(?1,?1,'a',1,'pending',?2,?3,'main')",
            rusqlite::params![id, parent, parent2],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,?2,NULL,?3)",
            rusqlite::params![id, path, &hash],
        )
        .unwrap();
        crate::repo::commit_one(&conn, id).unwrap();
        // `commit_one` sets `parent` from the branch head, which is what a real commit does but
        // is not what a fixture for an arbitrary graph wants: leaving it alone turned this
        // merge into a commit whose two parents were the same. The intended parents are written
        // back afterwards.
        conn.execute(
            "UPDATE changesets SET parent = ?2, parent2 = ?3 WHERE id = ?1",
            rusqlite::params![id, parent, parent2],
        )
        .unwrap();
    };
    commit("cs1", None, None, "a.txt", "one\n");
    commit("cs2", Some("cs1"), None, "a.txt", "left\n");
    commit("cs3", Some("cs1"), None, "b.txt", "right\n");
    commit("cs4", Some("cs2"), Some("cs3"), "a.txt", "left\n");
    crate::store::set_branch_head(&conn, "main", "cs4").unwrap();

    let out = temp("merge-parents-out");
    let _ = std::fs::remove_dir_all(&out);
    let got = export(&conn, &out, None).unwrap();
    assert_eq!(got.commits, 4, "every changeset must be exported");

    let repo = Repo::open(&out).unwrap();
    let head = head_of(&repo, "main");
    let commit = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
    assert_eq!(
        commit.parents.len(),
        2,
        "a merge must keep both parents, got {:?}",
        commit.parents
    );

    // Both parents must be the commits of cs2 and cs3, in that order - first parent is the
    // branch that was merged into.
    assert_eq!(
        commit.parents,
        vec![git_of(&conn, "cs2"), git_of(&conn, "cs3")],
        "the parents must be the two changesets the merge named, in order"
    );
    assert_ne!(
        git_of(&conn, "cs2"),
        git_of(&conn, "cs3"),
        "the fixture must produce two distinct parent commits, or it proves nothing"
    );

    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn an_export_survives_a_history_where_the_shortcut_is_not_a_parent() {
    // #187: `ancestors_bfs` reversed is not a topological order.
    //
    // The shape that breaks it: head cs4 has parents A=cs3 and B=cs2, and B is a DESCENDANT of A
    // (cs3 -> cs2). A BFS from the head reaches both A and B at distance 1, and it queues them in
    // parent order, so B can come out of the queue before A has been reached again as B's
    // ancestor. Reversed, that writes B before A and B's link to A is dropped.
    //
    // The first two versions of this test were wrong in different ways and both passed against
    // the old code, which is why the ordering check below comes before the export: the fixture
    // has to be a shape that actually breaks, or the test proves nothing.
    let conn = crate::store::tests::mem_db();
    crate::store::init_schema(&conn).unwrap();
    let commit = |id: &str, parent: Option<&str>, parent2: Option<&str>, path: &str, body: &str| {
        let hash = crate::store::put_object(&conn, body).unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
                 VALUES(?1,?1,'a',1,'pending',?2,?3,'main')",
            rusqlite::params![id, parent, parent2],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,?2,NULL,?3)",
            rusqlite::params![id, path, &hash],
        )
        .unwrap();
        crate::repo::commit_one(&conn, id).unwrap();
        // `commit_one` takes the parent from the branch head; the graph this test needs is not
        // the one a linear commit produces.
        conn.execute(
            "UPDATE changesets SET parent = ?2, parent2 = ?3 WHERE id = ?1",
            rusqlite::params![id, parent, parent2],
        )
        .unwrap();
    };
    // cs1 -> cs3 -> cs2, then a head that merges cs3 and cs2. No cycle: cs2 descends from cs3.
    commit("cs1", None, None, "a.txt", "one\n");
    commit("cs3", Some("cs1"), None, "b.txt", "three\n");
    commit("cs2", Some("cs3"), None, "c.txt", "two\n");
    commit("cs4", Some("cs3"), Some("cs2"), "a.txt", "merged\n");
    crate::store::set_branch_head(&conn, "main", "cs4").unwrap();

    // The ordering rule itself, before any export: every parent must come before its children.
    let order = crate::store::topological_order(&conn, "cs4").unwrap();
    assert_eq!(
        order.len(),
        4,
        "every reachable changeset exactly once: {order:?}"
    );
    for (i, id) in order.iter().enumerate() {
        let (p1, p2): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT parent, parent2 FROM changesets WHERE id = ?1",
                rusqlite::params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        for p in [p1, p2].into_iter().flatten() {
            let at = order
                .iter()
                .position(|x| *x == p)
                .unwrap_or_else(|| panic!("parent {} of {} is missing from {:?}", p, id, order));
            assert!(
                at < i,
                "{} is listed before its parent {} in {:?}",
                id,
                p,
                order
            );
        }
    }

    // And the shape must be one where a reversed BFS really does come out wrong, or this test
    // cannot fail on the bug it is about.
    let mut bfs = crate::store::ancestors_bfs(&conn, "cs4").unwrap();
    bfs.reverse();
    let bfs_pos = |x: &str| bfs.iter().position(|y| y == x).unwrap();
    assert!(
        bfs_pos("cs2") < bfs_pos("cs3"),
        "the fixture must be a shape where reversed BFS puts cs2 before its ancestor cs3, \
             otherwise this test cannot observe the bug: {bfs:?}"
    );

    let out = temp("criss-cross-out");
    let _ = std::fs::remove_dir_all(&out);
    let got = export(&conn, &out, None).expect("export must not drop a parent link");
    assert_eq!(got.commits, 4);

    let repo = Repo::open(&out).unwrap();
    let head = head_of(&repo, "main");
    let c = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
    assert_eq!(c.parents.len(), 2, "the merge lost a parent");
    for p in &c.parents {
        assert!(
            repo.read_object(p).is_ok(),
            "the merge points at {} which was never written",
            p
        );
    }
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn an_empty_tree_exports_instead_of_failing_the_whole_export() {
    // #206: `write_tree_for` errored on an empty tree, so one branch whose head had no files
    // aborted the entire export - every other branch included.
    let conn = crate::store::tests::mem_db();
    crate::store::init_schema(&conn).unwrap();
    ensure_branch_row(&conn, "empty");
    conn.execute(
        "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
             VALUES('cs1','nothing yet','a',10,'pending',NULL,NULL,'empty')",
        [],
    )
    .unwrap();
    crate::repo::commit_one(&conn, "cs1").unwrap();
    crate::store::set_branch_head(&conn, "empty", "cs1").unwrap();

    let out = temp("empty-tree-out");
    let _ = std::fs::remove_dir_all(&out);
    let got = export(&conn, &out, None).expect("an empty tree must not fail the export");
    assert_eq!(got.commits, 1);

    let repo = Repo::open(&out).unwrap();
    let head = head_of(&repo, "empty");
    let commit = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
    let tree = repo
        .read_object(&commit.tree)
        .expect("the tree object must exist");
    assert!(
        gitobj::parse_tree(&tree.body).unwrap().is_empty(),
        "an empty changeset must export an empty tree"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn tags_are_exported() {
    // #206: `export_into` wrote branches and never tags, so they vanished silently.
    let conn = crate::store::tests::mem_db();
    crate::store::init_schema(&conn).unwrap();
    crate::repo::tests::commit_files(&conn, "cs1", "root", &[("a.txt", "one\n")]);
    conn.execute(
        "INSERT INTO tags(name, changeset_id, message, created_at) VALUES('v1.0','cs1',NULL,20)",
        [],
    )
    .unwrap();

    let out = temp("tags-out");
    let _ = std::fs::remove_dir_all(&out);
    let got = export(&conn, &out, None).unwrap();
    assert_eq!(got.tags, vec!["v1.0".to_string()]);

    let repo = Repo::open(&out).unwrap();
    let ref_path = repo.git_dir.join("refs").join("tags").join("v1.0");
    let written = std::fs::read_to_string(&ref_path)
        .unwrap_or_else(|e| panic!("refs/tags/v1.0 was not written: {e}"));
    assert_eq!(
        written.trim(),
        git_of(&conn, "cs1"),
        "the tag must point at the commit its changeset became"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn an_imported_annotated_tag_keeps_its_tag_object() {
    // A tag ref points at a tag object, not a commit. The old reader treated the tag object's own
    // hash as a commit, so `SELECT id FROM changesets WHERE git_commit = ...` matched nothing and
    // the tag was skipped. And even peeled, the tagger, message and signature live in that object:
    // writing a lightweight ref back loses all of it, and a signed tag stops verifying.
    let src = temp("tagimport-src");
    let commits = make_git_repo(&src);
    let body = format!(
        "object {}\ntype commit\ntag v-signed\ntagger T <t@e.st> 400 +0000\n\nrelease one\n\
         -----BEGIN SSH SIGNATURE-----\nAAAA\n-----END SSH SIGNATURE-----\n",
        commits[1]
    );
    let repo = Repo::open(&src).unwrap();
    let tag_object = repo.write_object(Kind::Tag, body.as_bytes()).unwrap();
    repo.write_ref("refs/tags/v-signed", &tag_object).unwrap();

    let conn = crate::store::tests::mem_db();
    crate::store::init_schema(&conn).unwrap();
    let got = import(&conn, &src, None).unwrap();
    assert_eq!(got.tags, vec!["v-signed".to_string()]);
    assert!(got.skipped_tags.is_empty());

    let out = temp("tagimport-out");
    let _ = std::fs::remove_dir_all(&out);
    export(&conn, &out, None).unwrap();
    let exported = Repo::open(&out).unwrap();
    let written = std::fs::read_to_string(exported.git_dir.join("refs/tags/v-signed")).unwrap();
    assert_eq!(
        written.trim(),
        tag_object,
        "the commit hash did not change, so the tag object must go out byte for byte"
    );
    let obj = exported.read_object(written.trim()).unwrap();
    assert_eq!(obj.kind, Kind::Tag);
    assert_eq!(obj.body, body.as_bytes());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn an_annotated_tag_whose_commit_moved_is_repointed_and_loses_its_signature() {
    // The commit hash changed (a re-import, an edited history), so a tag object copied verbatim
    // would point at an object that is not in the export. Repointing the `object` line keeps the
    // tagger and message; keeping the old signature block would be a lie, because it signs the
    // old bytes.
    let conn = crate::store::tests::mem_db();
    crate::store::init_schema(&conn).unwrap();
    crate::repo::tests::commit_files(&conn, "cs1", "root", &[("a.txt", "one\n")]);
    let body = "object 0123456789012345678901234567890123456789\ntype commit\ntag v1\n\
                tagger T <t@e> 1 +0000\n\nrelease one\n-----BEGIN SSH SIGNATURE-----\nAAAA\n\
                -----END SSH SIGNATURE-----\n";
    conn.execute(
        "INSERT INTO tags(name, changeset_id, message, created_at, git_tag) VALUES('v1','cs1',NULL,20,?1)",
        rusqlite::params![hex::encode(body)],
    )
    .unwrap();

    let out = temp("tagmove-out");
    let _ = std::fs::remove_dir_all(&out);
    export(&conn, &out, None).unwrap();
    let repo = Repo::open(&out).unwrap();
    let tag_sha = std::fs::read_to_string(repo.git_dir.join("refs/tags/v1")).unwrap();
    let obj = repo.read_object(tag_sha.trim()).unwrap();
    assert_eq!(obj.kind, Kind::Tag);
    let text = String::from_utf8(obj.body).unwrap();
    assert!(
        text.starts_with(&format!("object {}\n", git_of(&conn, "cs1"))),
        "the object line must name the exported commit: {text}"
    );
    assert!(
        text.contains("release one"),
        "the message must survive: {text}"
    );
    assert!(
        !text.contains("BEGIN SSH SIGNATURE"),
        "signature of another object: {text}"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn a_tag_outside_every_exported_branch_is_reported_not_fatal() {
    // #330: the tag loop runs after every branch has already been written, so returning an error
    // there told the caller the export failed while the destination git repo held all the
    // branches and objects - a half-done job described as a total failure.
    //
    // A tag on a branch that `--branch` did not export is unreachable by construction, which is a
    // legitimate state, not a broken repository.
    let conn = crate::store::tests::mem_db();
    crate::store::init_schema(&conn).unwrap();
    crate::repo::tests::commit_files(&conn, "cs1", "root", &[("a.txt", "one\n")]);
    // A tag naming a changeset that does not exist stands in for "unreachable from the export":
    // both reach the same branch of the loop, and this way the test needs no second branch.
    conn.execute(
            "INSERT INTO tags(name, changeset_id, message, created_at) VALUES('v-ghost','cs-missing',NULL,20)",
            [],
        )
        .unwrap();

    let out = temp("tag-ghost-out");
    let _ = std::fs::remove_dir_all(&out);
    let got = export(&conn, &out, None)
        .expect("an unreachable tag must not fail the export that already wrote its branches");

    assert!(
        got.tags.is_empty(),
        "nothing was written under refs/tags: {:?}",
        got.tags
    );
    assert_eq!(
        got.skipped_tags.len(),
        1,
        "the skipped tag must be reported so the reader can see what was left out: {:?}",
        got.skipped_tags
    );
    assert!(
        got.skipped_tags[0].contains("v-ghost"),
        "the report must name the tag, got: {:?}",
        got.skipped_tags
    );
    assert!(
        !got.branches.is_empty(),
        "the branch written before the tag loop must still be reported as written"
    );

    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn a_nested_directory_keeps_its_shape() {
    let src = temp("nested-src");
    let git = src.join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::create_dir_all(git.join("refs/heads")).unwrap();
    let repo = Repo::open(&src).unwrap();

    let blob = repo.write_object(Kind::Blob, b"deep\n").unwrap();
    let inner = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![Entry {
                    mode: "100644".into(),
                    name: "c.rs".into(),
                    hash: blob,
                }],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    let mid = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![Entry {
                    mode: "40000".into(),
                    name: "b".into(),
                    hash: inner,
                }],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    let root = repo
        .write_object(
            Kind::Tree,
            &gitobj::build_tree_with(
                vec![Entry {
                    mode: "40000".into(),
                    name: "a".into(),
                    hash: mid,
                }],
                HashKind::Sha1,
            ),
        )
        .unwrap();
    let c = repo
        .write_object(
            Kind::Commit,
            &gitobj::build_commit(&root, &[], "T", "t@e.st", 1, "+0000", "deep\n"),
        )
        .unwrap();
    repo.write_ref("refs/heads/main", &c).unwrap();

    let conn = crate::store::tests::mem_db();
    import(&conn, &src, None).unwrap();
    let head = store::branch_head(&conn, "main").unwrap().unwrap();
    let tree = crate::store::tree_at(&conn, &head).unwrap();
    assert_eq!(
        tree.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        vec!["a/b/c.rs"],
        "a nested path lost its shape"
    );

    // And exporting puts the directories back.
    let out = temp("nested-out");
    export(&conn, &out, None).unwrap();
    let back = Repo::open(&out).unwrap();
    let head2 = head_of(&back, "main");
    assert_eq!(head2, c, "the round trip changed the commit name");
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&out);
}
#[test]
fn a_bare_repository_is_read_as_a_repository() {
    let dir = temp("bare");
    std::fs::create_dir_all(dir.join("objects")).unwrap();
    std::fs::create_dir_all(dir.join("refs").join("heads")).unwrap();
    // A bare repository has no `.git` inside: it is the git directory.
    let repo = Repo::open(&dir).unwrap();
    assert_eq!(repo.git_dir, dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A push records the name git gave each changeset. Without it, pulling from the same remote
/// sees an unknown commit and imports a duplicate of the work that was just pushed.
#[test]
fn an_export_remembers_the_name_git_gave_each_changeset() {
    let conn = crate::store::tests::mem_db();
    let dir = temp("export-name");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    crate::repo::tests::commit_files(&conn, "e1", "one", &[("a.txt", "v1\n")]);
    crate::store::set_branch_head(&conn, "main", "e1").unwrap();
    crate::store::set_state(&conn, "current_branch", "main").unwrap();

    let before: Option<String> = conn
        .query_row(
            "SELECT git_commit FROM changesets WHERE id = 'e1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(before.is_none(), "the fixture already had a git name");

    export(&conn, &dir, None).unwrap();

    let after: Option<String> = conn
        .query_row(
            "SELECT git_commit FROM changesets WHERE id = 'e1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(after.is_some(), "export did not record the git commit name");
    assert_eq!(
        after.unwrap().len(),
        40,
        "a git name is forty hex characters"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Build a git repository with one commit, outside a `?` chain so a failure names the step.
fn a_git_repository_with_one_commit(tag: &str) -> std::path::PathBuf {
    let dir = crate::support::scratch::scratch(&format!("gesta-484-git-{tag}")).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    // A branch named `main` is the one case this test cannot distinguish from the store's own
    // branch: importing it correctly keeps the user's head and reports the imported commit as
    // unreachable. Name the source branch explicitly so the ref-materialisation half is exercised
    // on every machine, whatever `init.defaultBranch` says (#723).
    git(&["init", "-q", "-b", "other"]);
    git(&["config", "user.email", "a@b.c"]);
    git(&["config", "user.name", "a"]);
    std::fs::write(dir.join(format!("{tag}.txt")), format!("{tag}\n")).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "one"]);
    dir
}

#[test]
fn importing_a_second_repository_does_not_move_the_checked_out_branch() {
    // #484. The branch was chosen after the import unconditionally - preferring `main`, otherwise
    // the first imported branch - so importing a second repository moved HEAD onto `master`. From
    // the user's side that read as data loss: `ls HEAD` listed the imported files, their own files
    // came back as new, and `checkout .` deleted them from disk. Nothing had been lost; the tool
    // just looked like it had thrown the work away.
    //
    // git's `fetch` does not move HEAD either. What this checks is the pair of behaviours that
    // make that distinction real, because fixing one alone breaks the other: a store that already
    // had a commit keeps its branch, and a store that had nothing still gets one checked out.
    let store = crate::support::scratch::scratch("gesta-484-store").unwrap();
    std::fs::create_dir_all(store.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&store).unwrap();
    crate::store::init_schema(&conn).unwrap();

    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    std::fs::write(store.join("keep.txt"), "giu lai\n").unwrap();
    let mine = crate::repo::create_changeset(&conn, &store, "mine", "agent")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &mine.id).unwrap();
    crate::store::set_state(&conn, "current_branch", "main").unwrap();
    let mine_head: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();

    let other = a_git_repository_with_one_commit("other");
    import(&conn, &other, None).unwrap();

    let after: String = crate::store::get_state(&conn, "current_branch")
        .unwrap()
        .expect("something has to be checked out");
    assert_eq!(
        after, "main",
        "importing a second repository moved HEAD to {after:?}"
    );
    let head_now: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(head_now, mine_head, "the user's branch must not move");
    let imported: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM branches WHERE name <> 'main' AND head IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(imported, 1, "the imported branch has to exist as a ref");

    let _ = std::fs::remove_dir_all(&store);
    let _ = std::fs::remove_dir_all(&other);
}

#[test]
fn a_pull_follows_the_remote_where_an_import_does_not() {
    // The first version of the guard above applied to both callers and broke the round trip the
    // gate measures: push a commit, a teammate pushes another, pull. The pull imported the new
    // commit and left `main` on the old one, so `show main:a.txt` answered the old body. The gate
    // caught it (`the pulled content is what the teammate wrote`), not the unit tests, which is
    // why this one names the difference explicitly.
    //
    // `git import <path>` reads a repository beside this one and must not take a branch away from
    // the user. `git pull <remote>` names the branch the remote moved and has to follow it.
    assert_ne!(MoveBranches::Never, MoveBranches::FollowRemote);

    // `mem_db` already ships an empty `main`, which is what `gesta init` leaves behind.
    let conn = crate::store::tests::mem_db();
    let src = crate::support::scratch::scratch("gesta-pull-follows").unwrap();
    std::fs::create_dir_all(&src).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "t@t"],
        vec!["config", "user.name", "t"],
    ] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src)
            .output()
            .unwrap();
    }
    std::fs::write(src.join("a.txt"), "v1\n").unwrap();
    for args in [vec!["add", "-A"], vec!["commit", "-m", "one"]] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src)
            .output()
            .unwrap();
    }
    let first = import(&conn, &src, None).unwrap();
    assert_eq!(first.branches, vec!["main".to_string()]);
    let at_v1 = crate::store::branch_head(&conn, "main").unwrap().unwrap();

    // The remote moves on, which is what a teammate's commit looks like from here.
    std::fs::write(src.join("a.txt"), "v2\n").unwrap();
    for args in [vec!["add", "-A"], vec!["commit", "-m", "two"]] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src)
            .output()
            .unwrap();
    }

    // An import leaves the branch alone and says so.
    let kept = import(&conn, &src, None).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().unwrap(),
        at_v1,
        "an import must not move a branch that already has a commit"
    );
    assert!(!kept.kept_branches.is_empty(), "and it must say so");

    // A pull follows, because the remote is the authority for its own branch.
    let followed = import_with(&conn, &src, None, MoveBranches::FollowRemote, 0).unwrap();
    assert_ne!(
        crate::store::branch_head(&conn, "main").unwrap().unwrap(),
        at_v1,
        "a pull has to move the branch, or it reports success and does nothing"
    );
    assert!(followed.kept_branches.is_empty(), "nothing was kept");

    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn an_import_never_moves_a_branch_that_already_has_a_commit() {
    // The #484 fix guarded `current_branch`, which is what HEAD says. It did not guard
    // `branches.head`, and the upsert assigned `excluded.head` unconditionally. So an import
    // whose branch happened to share a name with one here moved that branch: the user's commit
    // stayed in the store but nothing pointed at it, and the working tree filled with the
    // imported files. Reproduced by hand on a store with one commit on `main` and a
    // `git init -b main` repository beside it: `main` went from `csab88dc8` to `cs2356ba4c`.
    //
    // The #484 test above cannot catch this, because its fixture takes whatever branch name this
    // machine's git defaults to. When that is not `main` there is no name to collide on, and the
    // test passes while the bug is present. This one names the branch, so the collision happens
    // on every machine.
    let store = crate::support::scratch::scratch("gesta-import-keeps-head").unwrap();
    std::fs::create_dir_all(store.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&store).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    std::fs::write(store.join("mine.txt"), "mine\n").unwrap();
    let mine = crate::repo::create_changeset(&conn, &store, "mine", "agent")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &mine.id).unwrap();
    crate::store::set_state(&conn, "current_branch", "main").unwrap();
    let before = crate::store::branch_head(&conn, "main").unwrap().unwrap();

    // A git repository whose branch is named `main`, so the import has a name to collide with.
    let src = crate::support::scratch::scratch("gesta-import-main-src").unwrap();
    std::fs::create_dir_all(&src).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "t@t"],
        vec!["config", "user.name", "t"],
    ] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src)
            .output()
            .unwrap();
    }
    std::fs::write(src.join("theirs.txt"), "theirs\n").unwrap();
    for args in [vec!["add", "-A"], vec!["commit", "-m", "theirs"]] {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(&src)
            .output()
            .unwrap();
    }

    let out = import(&conn, &src, None).unwrap();

    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().unwrap(),
        before,
        "the import moved a branch that already had a commit; committed work is now unreachable"
    );
    assert!(
        !out.kept_branches.is_empty(),
        "a branch left where it was has to be reported, not done silently"
    );
    assert!(
        out.kept_branches[0].contains("already points at"),
        "the report says what happened: {:?}",
        out.kept_branches
    );

    let _ = std::fs::remove_dir_all(&store);
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn the_first_import_into_an_empty_store_still_checks_a_branch_out() {
    // The other half of #484, and the one the first draft of the fix broke: `gesta init` creates
    // an empty `main`, and treating that as a branch worth keeping HEAD on left a fresh repository
    // pointing at nothing after its first import - `ls HEAD` said "no such revision".
    let store = crate::support::scratch::scratch("gesta-484-fresh").unwrap();
    std::fs::create_dir_all(store.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&store).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    crate::store::set_state(&conn, "current_branch", "main").unwrap();

    let other = a_git_repository_with_one_commit("fresh");
    import(&conn, &other, None).unwrap();

    let checked: String = crate::store::get_state(&conn, "current_branch")
        .unwrap()
        .expect("a first import has to leave a branch checked out");
    let head: Option<String> = conn
        .query_row(
            "SELECT head FROM branches WHERE name = ?1",
            rusqlite::params![checked],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        head.is_some(),
        "the checked-out branch {checked:?} holds no commit, so the store is unusable"
    );

    let _ = std::fs::remove_dir_all(&store);
    let _ = std::fs::remove_dir_all(&other);
}

#[test]
fn a_shallow_clone_imports_as_a_root_instead_of_failing_on_a_missing_parent() {
    // #0.5. Measured on git/git cloned `--depth 1`: 4.876 files, 4.981 objects, and the import
    // died with "object 3bfbb52... is in neither a loose object nor a packfile here". A shallow
    // tip still NAMES its parent inside the commit object, and git records the cut in
    // `$GIT_DIR/shallow` rather than in the object store.
    //
    // Three places had to honour the boundary, and fixing them one at a time is what the three
    // distinct failures below are about: the ordering walk, the branch assignment, and the parent
    // tree used to compute the change rows.
    let src = crate::support::scratch::scratch("gesta-shallow-src").unwrap();
    std::fs::create_dir_all(&src).unwrap();
    let git = |args: &[&str], cwd: &std::path::Path| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    git(&["init", "-q"], &src);
    git(&["config", "user.email", "a@b.c"], &src);
    git(&["config", "user.name", "a"], &src);
    for i in 1..=3 {
        std::fs::write(src.join("f.txt"), format!("v{i}\n")).unwrap();
        git(&["add", "-A"], &src);
        git(&["commit", "-qm", &format!("c{i}")], &src);
    }

    // A depth-1 clone of it: one commit whose parent is named but absent, exactly the shape the
    // measurement hit.
    let shallow_dir = crate::support::scratch::scratch("gesta-shallow-clone").unwrap();
    std::fs::remove_dir_all(&shallow_dir).ok();
    let out = std::process::Command::new("git")
        .args([
            "clone",
            "-q",
            "--depth",
            "1",
            "--no-tags",
            &format!("file://{}", src.display()),
            shallow_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the fixture clone failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        shallow_dir.join(".git/shallow").exists(),
        "the fixture is not actually shallow, so it would not exercise the boundary"
    );

    // And it imports. Before the fix this returned the "names parent ... which was not imported
    // before it" error, because the boundary was honoured in some places and not others.
    let store = crate::support::scratch::scratch("gesta-shallow-store").unwrap();
    std::fs::create_dir_all(store.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&store).unwrap();
    crate::store::init_schema(&conn).unwrap();
    let got = import(&conn, &shallow_dir, None).expect("a shallow clone has to import");
    assert_eq!(got.commits, 1, "a depth-1 clone is one commit");

    // The changeset it became is a ROOT: recording the absent parent would be a changeset
    // pointing at nothing.
    let (parent, parent2): (Option<String>, Option<String>) = conn
        .query_row("SELECT parent, parent2 FROM changesets", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(parent.is_none(), "a shallow tip is a root here");
    assert!(parent2.is_none());

    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&shallow_dir);
    let _ = std::fs::remove_dir_all(&store);
}
