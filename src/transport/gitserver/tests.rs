//! The tests for this module, kept beside the code rather than under it.

use super::*;

#[test]
fn a_ref_name_that_would_escape_the_scratch_repository_is_refused() {
    // #151: the server builds `refs/heads/<name>` from the request body. `Path::join` does not
    // sanitise, so `../../../x` resolves outside the scratch directory and an absolute name
    // discards the prefix outright: a push could create or overwrite any file the server can
    // write.
    for bad in [
        "../../../etc/passwd",
        "/etc/passwd",
        "..",
        "a/../../b",
        "",
        "@",
        "refs/heads/x.lock",
        "a b",
        "a:b",
        "a?b",
        "a*b",
        "a[b",
        "a\\b",
        "a~b",
        "a^b",
        "a..b",
        "a@{0}",
        ".hidden",
        "a//b",
        "a/",
        "/a",
    ] {
        assert!(
            !is_ref_name(bad),
            "{bad:?} must not be accepted as a ref name"
        );
    }
    // The names a real client sends are accepted, so the check does not refuse ordinary pushes.
    for ok in [
        "main",
        "feature/x",
        "refs/heads/main",
        "release/1.0",
        "a-b_c.d",
    ] {
        assert!(is_ref_name(ok), "{ok} must be accepted as a ref name");
    }
}

#[test]
fn a_push_naming_a_climbing_ref_is_refused_at_the_parse_site() {
    // Refused while splitting the body, so nothing is written before the decision.
    let line = format!(
        "{} {} refs/heads/../../../etc/passwd\0 report-status\n",
        "a".repeat(40),
        "b".repeat(40)
    );
    let framed = format!("{:04x}{}", line.len() + 4, line);
    let body = format!("{}0000", framed);
    let err = match split_push(body.as_bytes()) {
        Ok(_) => panic!("a climbing ref was accepted"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("not a ref name") && err.contains("../../../etc/passwd"),
        "the refusal must name the offending ref: {err}"
    );

    // An ordinary ref still parses.
    let ok_line = format!(
        "{} {} refs/heads/feature/x\0 report-status\n",
        "a".repeat(40),
        "b".repeat(40)
    );
    let ok_body = format!("{:04x}{}0000", ok_line.len() + 4, ok_line);
    let (cmds, _) = match split_push(ok_body.as_bytes()) {
        Ok(v) => v,
        Err(e) => panic!("an ordinary ref must parse: {e}"),
    };
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].name.as_str(), "refs/heads/feature/x");
}

#[test]
fn a_delta_pack_still_names_every_object_it_wrote() {
    // The pack writer now replaces a body with a delta against an earlier object. A delta that
    // rebuilds to the wrong bytes makes git reject the whole pack with a message about a bad
    // object, so the count and the offsets have to agree with what was written.
    let entries = vec![
        Entry {
            sha: "test-1".into(),
            kind: 3,
            body: b"the quick brown fox jumps over the lazy dog\n".repeat(40),
        },
        Entry {
            sha: "test-1".into(),
            kind: 3,
            body: {
                let mut v = b"the quick brown fox jumps over the lazy dog\n".repeat(40);
                v.extend_from_slice(b"one more line\n");
                v
            },
        },
    ];
    let pack = write_pack(&entries).unwrap();
    assert_eq!(&pack[..4], b"PACK");
    let count = u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]);
    assert_eq!(count, 2, "the header must name both objects");

    // The second object should have been written as a delta: a copy of the first plus one line
    // costs far less than the body itself.
    assert!(
        pack.len() < entries[1].body.len(),
        "a two-line change should not cost a whole body: pack {} bytes, body {}",
        pack.len(),
        entries[1].body.len()
    );
}

#[test]
fn a_pkt_line_counts_its_own_header() {
    let got = pkt_line(b"hello\n");
    assert_eq!(
        &got[..4],
        b"000a",
        "6 bytes of payload plus a 4 byte header"
    );
    assert_eq!(&got[4..], b"hello\n");
}

#[test]
fn a_flush_is_four_zeroes() {
    assert_eq!(flush(), b"0000".to_vec());
}

#[test]
fn the_first_ref_line_carries_capabilities_after_a_nul() {
    let refs = vec![
        ("refs/heads/main".to_string(), "a".repeat(40)),
        ("refs/heads/dev".to_string(), "b".repeat(40)),
    ];
    let out = ref_advertisement(&refs, &["ofs-delta", "side-band-64k"]);
    let text = String::from_utf8_lossy(&out);
    let first = text.split('\n').next().unwrap();
    assert!(
        first.contains('\0'),
        "the first line needs the capabilities"
    );
    assert!(first.contains("ofs-delta"));
    // Only the first. A client reads capabilities once.
    let second = text.split('\n').nth(1).unwrap();
    assert!(
        !second.contains('\0'),
        "capabilities belong to one line only"
    );
    assert!(out.ends_with(b"0000"));
}

#[test]
fn the_empty_repository_advertisement_keeps_the_sha_and_the_name_in_their_own_fields() {
    // #172: `ref_advertisement` reads each entry as `(name, sha)` and writes `"{sha} {name}"`.
    // The empty-repository branch pushed the tuple the other way round, so the ref name arrived
    // as 40 zeroes and the sha field carried `capabilities^{}` *and* a NUL. git parses that as a
    // ref named `capabilities^{}` with garbled capabilities, so the first push to a fresh
    // repository is told about a ref that does not exist.
    let dir = std::env::temp_dir().join(format!("gesta-adv-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&dir).unwrap();
    crate::store::init_schema(&conn).unwrap();
    // No branch, no changeset: `open_repo_for_serve` then has nothing to advertise, which is
    // exactly the empty-repository path.
    drop(conn);

    let out = advertise_receive(&dir).unwrap();
    let text = String::from_utf8_lossy(&out);
    let zero = "0".repeat(40);

    // Through the same reader a client-equivalent uses, so the pkt-line length header is not
    // read as part of the sha.
    let lines = read_pkt_lines(&out);

    // The service line, the empty-repo ref line, then a flush.
    let ref_line = lines
        .iter()
        .find(|l| l.contains("capabilities^{}"))
        .unwrap_or_else(|| panic!("no capabilities line in {:?}", lines));

    let (rest, caps) = ref_line
        .split_once('\0')
        .unwrap_or_else(|| panic!("the capabilities line has no NUL: {:?}", ref_line));
    assert_eq!(
        caps, "report-status delete-refs object-format=sha1",
        "the capabilities are garbled: {:?}",
        caps
    );
    assert!(
        !caps.contains('\0'),
        "a NUL leaked into the capabilities field: {:?}",
        caps
    );

    let (sha, name) = rest
        .split_once(' ')
        .unwrap_or_else(|| panic!("the capabilities line has no space: {:?}", rest));
    assert_eq!(sha, zero, "the sha field is not the zero id: {:?}", sha);
    assert_eq!(
        name, "capabilities^{}",
        "the ref name field is not `capabilities^{{}}`: {:?}",
        name
    );

    // One NUL for the whole advertisement: the empty-repo line carries the capabilities, and a
    // second NUL would end the ref section early for a strict client.
    assert_eq!(
        out.iter().filter(|b| **b == 0).count(),
        1,
        "the advertisement has more than one NUL: {:?}",
        text
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pkt_lines_round_trip() {
    let body = [pkt_line(b"want abc\n"), pkt_line(b"done\n"), flush()].concat();
    let got = read_pkt_lines(&body);
    assert_eq!(got, vec!["want abc".to_string(), "done".to_string()]);
}

#[test]
fn a_truncated_pkt_line_is_not_panicked_over() {
    // A body that claims more bytes than it holds is a client bug or a truncation, and reading
    // it must stop rather than slice past the end.
    let got = read_pkt_lines(b"0064short");
    assert!(got.is_empty());
}

#[test]
fn a_pack_starts_with_the_magic_version_and_count() {
    let entries = vec![Entry {
        sha: "test-hello".into(),
        kind: 3,
        body: b"hello\n".to_vec(),
    }];
    let pack = write_pack(&entries).unwrap();
    assert_eq!(&pack[..4], b"PACK");
    assert_eq!(u32::from_be_bytes([pack[4], pack[5], pack[6], pack[7]]), 2);
    assert_eq!(
        u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]),
        1
    );
    // Four header bytes, four version, four count, then the object, then a 20 byte checksum.
    assert!(pack.len() > 12 + 20);
}

#[test]
fn an_object_larger_than_fifteen_bytes_declares_its_size_across_bytes() {
    let body = vec![b'x'; 300];
    let entries = vec![Entry {
        sha: "test-large".into(),
        kind: 3,
        body: body.clone(),
    }];
    let pack = write_pack(&entries).unwrap();
    // Read the varint back the way git does. The type lives in the FIRST byte, and the loop
    // moves past it: reading the type after the loop reads the last size byte, which is how this
    // test failed while the encoder was correct.
    let mut i = 12;
    let kind = (pack[i] >> 4) & 0x7;
    let mut size = (pack[i] & 0x0f) as usize;
    let mut shift = 4;
    while pack[i] & 0x80 != 0 {
        i += 1;
        size |= ((pack[i] & 0x7f) as usize) << shift;
        shift += 7;
    }
    assert_eq!(size, 300, "the size varint did not survive");
    assert_eq!(kind, 3, "the type is a blob");
}
#[test]
fn an_empty_push_that_names_an_unknown_head_is_refused_not_ok() {
    // #440. An empty pack was treated as "a move to a commit the server already holds" and answered
    // `ok <ref>` without looking. A client whose own store disagrees, or a hand-written request,
    // claims a head the server has never seen: the server said ok, the branch stayed where it was,
    // and git printed `- [new branch]` while the next fetch showed the old head again.
    //
    // Two cases, and they have to be told apart - answering `ng` to both would break the ordinary
    // "re-push a branch that is already there" that this path exists for.
    let d = std::env::temp_dir().join(format!("gesta-emptypush-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    std::fs::write(d.join("a.txt"), "one\n").unwrap();
    let first = crate::repo::create_changeset(&conn, &d, "first", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &first.id).unwrap();
    // The id a client names is the git commit, not the changeset id, and it has to be the one the
    // import recorded - so read it back instead of assuming its shape.
    let head: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();
    // A repository written locally has no git commit id: `git_commit` is filled in by the
    // importer, and `commit_one` does not invent one. A client can only name a commit the server
    // advertised, so the fixture stamps the id the advertisement would carry.
    let git_head = "a".repeat(39) + "b";
    conn.execute(
        "UPDATE changesets SET git_commit = ?1 WHERE id = ?2",
        rusqlite::params![git_head, head],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    drop(conn);

    let zero = "0".repeat(40);
    // `old` is what the client believes the branch holds. `side` does not exist yet, so the
    // honest client value is zero - the same thing git sends for a branch it has never seen. Using
    // `git_head` there made the stale check answer first, and the test then proved the wrong
    // refusal.
    let empty_push = |old: &str, new: &str| {
        let cmd = format!("{} {} refs/heads/side\0 report-status", old, new);
        let payload = cmd.as_bytes();
        let mut body = Vec::new();
        body.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
        body.extend_from_slice(payload);
        body.extend_from_slice(b"0000");
        String::from_utf8_lossy(
            &receive_pack_scoped(&d, &body, None, None, "tester")
                .expect("an empty push is not a transport error"),
        )
        .to_string()
    };

    // A head the server has never seen: refused, and it says what is missing. Forty hex digits is
    // the shape the parser accepts as a commit id, so the refusal under test is the missing-object
    // one, not "that is not an oid".
    let unknown = "f".repeat(40);
    let reply = empty_push(&zero, &unknown);
    assert!(
        reply.contains("ng refs/heads/side"),
        "an unknown head must not be accepted: {reply}"
    );
    assert!(
        reply.contains("are not here"),
        "the refusal has to say the objects are missing: {reply}"
    );
    let conn = crate::store::open_db(&d).unwrap();
    let side: Option<String> = conn
        .query_row("SELECT head FROM branches WHERE name = 'side'", [], |r| {
            r.get(0)
        })
        .ok();
    assert_ne!(
        side,
        Some(unknown.clone()),
        "the refused head must not have been written"
    );

    // A head the server does hold: accepted, and the branch actually moves. Answering ok and
    // leaving the old head in place is the same lie in a quieter form.
    let reply = empty_push(&zero, &git_head);
    assert!(
        reply.contains("ok refs/heads/side"),
        "a known head has to be accepted: {reply}"
    );
    let side: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'side'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(side, head, "the accepted push has to move the branch");
    drop(conn);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_push_that_deletes_a_ref_is_a_deletion_not_a_success() {
    // A push with no pack used to answer `ok` for every command without touching anything, so git
    // printed `- [deleted] branch` and the branch was still on the server. This checks the empty
    // pack path against a real repository rather than against the bytes.
    let d = std::env::temp_dir().join(format!("gesta-delref-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    // A branch has to point at a commit to appear in the served refs, which is the same shape a
    // client sees after fetching. A branch with a NULL head is not advertised, and a commit needs
    // the branch to exist first.
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    std::fs::write(d.join("a.txt"), "one\n").unwrap();
    let first = crate::repo::create_changeset(&conn, &d, "first", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &first.id).unwrap();
    let head: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();
    for name in ["keep", "gone"] {
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, ?2, 0, NULL)",
            rusqlite::params![name, head],
        )
        .unwrap();
    }
    drop(conn);

    // The client believes `gone` is at a commit it never fetched, so pass zeros for `old`, which is
    // what a client sends when it has not seen the ref.
    let zero = "0".repeat(40);
    let cmd = format!(
        "{} {} refs/heads/gone\0 report-status delete-refs",
        zero, zero
    );
    let mut body = Vec::new();
    let payload = cmd.as_bytes();
    body.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
    body.extend_from_slice(payload);
    body.extend_from_slice(b"0000");

    let reply =
        receive_pack_scoped(&d, &body, None, None, "tester").expect("a deletion needs no pack");
    let text = String::from_utf8_lossy(&reply);
    assert!(text.contains("ok refs/heads/gone"), "reply: {}", text);

    let conn = crate::store::open_db(&d).unwrap();
    let left: Vec<String> = conn
        .prepare("SELECT name FROM branches ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        left,
        vec!["keep".to_string(), "main".to_string()],
        "gone must be deleted"
    );

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_refused_push_puts_an_existing_branch_back_head_and_tree() {
    // #271 (a) and (b): the branch scope and the path scope sent `ng` and left the branch at the
    // commit the import had just moved it to. The tree was the worse half: the path-scope path ran
    // a bare `UPDATE branches SET head`, so `branch_tree` still described the refused commit and
    // every file of it read as a local change.
    let d = std::env::temp_dir().join(format!("gesta-rb-existing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();

    std::fs::write(d.join("a.txt"), "one\n").unwrap();
    let good = crate::repo::create_changeset(&conn, &d, "good", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &good.id).unwrap();

    // How the branch looked before the refused push.
    let before: Vec<(String, Option<String>, Option<String>)> =
        vec![("main".to_string(), None, Some(good.id.clone()))];

    // What the import did: move the branch onto a commit the token may not write.
    std::fs::write(d.join("a.txt"), "one\nrefused\n").unwrap();
    let bad = crate::repo::create_changeset(&conn, &d, "refused", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &bad.id).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().as_deref(),
        Some(bad.id.as_str()),
        "the fixture must reproduce the state a refusal finds: the import already moved the branch"
    );

    let errs = rollback_branch(&conn, &before, "main");
    assert!(errs.is_empty(), "the rollback must succeed: {errs:?}");

    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().as_deref(),
        Some(good.id.as_str()),
        "the head must be back where it was"
    );
    // The half the bare UPDATE got wrong: the tree has to follow the head.
    let tree = crate::repo::committed_tree(&conn, "main").unwrap();
    assert_eq!(
        tree.keys().cloned().collect::<Vec<_>>(),
        vec!["a.txt".to_string()],
        "the tree must describe the restored head, not the refused commit"
    );

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_refused_push_to_a_new_branch_leaves_no_branch_behind() {
    // #271 (b) on a new branch: `before.head` was None and nothing was rolled back at all, so the
    // import's own branch creation survived the refusal. A token scoped to `main` could create a
    // `release` branch pointing at a commit it was never allowed to write.
    let d = std::env::temp_dir().join(format!("gesta-rb-new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();

    std::fs::write(d.join("a.txt"), "one\n").unwrap();
    let cs = crate::repo::create_changeset(&conn, &d, "one", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &cs.id).unwrap();

    // `sneaky` is what the import created for a ref this push may not write.
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('sneaky', ?1, 0, 'main')",
        rusqlite::params![cs.id],
    )
    .unwrap();
    crate::store::refresh_branch_tree(&conn, "sneaky").unwrap();
    // `before` has no entry for it, which is how the refusal knows the push created it.
    let before: Vec<(String, Option<String>, Option<String>)> =
        vec![("main".to_string(), None, Some(cs.id.clone()))];

    let errs = rollback_branch(&conn, &before, "sneaky");
    assert!(
        errs.is_empty(),
        "dropping a created branch must succeed: {errs:?}"
    );

    let left: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM branches WHERE name = 'sneaky'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        left, 0,
        "a branch the refused push created must not survive it"
    );
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM branch_tree WHERE branch = 'sneaky'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "and neither must its tree rows");
    // The branch that existed before is untouched.
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().as_deref(),
        Some(cs.id.as_str())
    );

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_last_branch_cannot_be_deleted() {
    // A repository with no branch reports "there are no branches yet" for every command that
    // needs one, which is a repository nobody can work in.
    let d = std::env::temp_dir().join(format!("gesta-lastbr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    // A commit needs a branch to land on, and `init_schema` does not create one: that is what
    // `gesta init` does. The branch is renamed afterwards so this test owns the only one.
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    std::fs::write(d.join("a.txt"), "one\n").unwrap();
    let first = crate::repo::create_changeset(&conn, &d, "first", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &first.id).unwrap();
    conn.execute("UPDATE branches SET name = 'only' WHERE name = 'main'", [])
        .unwrap();
    drop(conn);

    let zero = "0".repeat(40);
    let cmd = format!(
        "{} {} refs/heads/only\0 report-status delete-refs",
        zero, zero
    );
    let mut body = Vec::new();
    let payload = cmd.as_bytes();
    body.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
    body.extend_from_slice(payload);
    body.extend_from_slice(b"0000");

    let reply = receive_pack_scoped(&d, &body, None, None, "tester").unwrap();
    let text = String::from_utf8_lossy(&reply);
    assert!(text.contains("ng refs/heads/only"), "reply: {}", text);
    assert!(text.contains("last branch"), "reply: {}", text);

    let conn = crate::store::open_db(&d).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM branches", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1, "the last branch must still be there");

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_push_that_rewinds_a_branch_is_refused_and_audited() {
    // The receive-pack protocol has no force bit, so the client decides whether to send a
    // non-fast-forward update. A server that only compares `old` with the head it holds accepts a
    // rewind: the branch moves to a commit that does not contain the commits it had. This is the
    // `git push --force` shape, on the path with no pack to unpack.
    let d = std::env::temp_dir().join(format!("gesta-ff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    std::fs::write(d.join("a.txt"), "one\n").unwrap();
    let c1 = crate::repo::create_changeset(&conn, &d, "first", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &c1.id).unwrap();
    std::fs::write(d.join("a.txt"), "one\ntwo\n").unwrap();
    let c2 = crate::repo::create_changeset(&conn, &d, "second", "t")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &c2.id).unwrap();
    // `feature` is left at c1 so a later push can legally fast-forward it to c2.
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('feature', ?1, 0, 'main')",
        rusqlite::params![c1.id],
    )
    .unwrap();
    drop(conn);

    // The shas a client sees in the advertisement come from the export, not from the changeset
    // ids, so the push has to name the exported ones. Stamping `git_commit` with hand-made hex
    // was the first draft and the server answered "the branch moved on the server" before the
    // fast-forward rule was reached: the stale check compares the push against the exported shas, not against the stamped ones.
    let served = crate::transport::http::open_repo_for_serve(&d).unwrap();
    let sha = |b: &str| {
        served
            .refs
            .iter()
            .find(|(n, _)| n == b)
            .map(|(_, s)| s.clone())
            .unwrap_or_else(|| panic!("no ref {b} in {:?}", served.refs))
    };
    let (g1, g2) = (sha("feature"), sha("main"));
    let conn = crate::store::open_db(&d).unwrap();
    conn.execute(
        "UPDATE changesets SET git_commit = ?1 WHERE id = ?2",
        rusqlite::params![g1, c1.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE changesets SET git_commit = ?1 WHERE id = ?2",
        rusqlite::params![g2, c2.id],
    )
    .unwrap();
    drop(conn);

    let push = |old: &str, new: &str, branch: &str| {
        let cmd = format!("{} {} refs/heads/{}\0 report-status", old, new, branch);
        let payload = cmd.as_bytes();
        let mut body = Vec::new();
        body.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
        body.extend_from_slice(payload);
        body.extend_from_slice(b"0000");
        String::from_utf8_lossy(
            &receive_pack_scoped(&d, &body, None, None, "tester")
                .expect("an empty push is not a transport error"),
        )
        .to_string()
    };

    // A rewind of main to its parent, which is what a client sends after rewriting the head.
    let reply = push(&g2, &g1, "main");
    assert!(
        reply.contains("ng refs/heads/main"),
        "a rewind must be refused: {reply}"
    );
    assert!(
        reply.contains("not a fast-forward"),
        "the refusal has to name the rule: {reply}"
    );
    let conn = crate::store::open_db(&d).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().as_deref(),
        Some(c2.id.as_str()),
        "a refused rewind must leave the branch where it was"
    );
    let audit = std::fs::read_to_string(d.join(".gesta/audit.log")).unwrap_or_default();
    assert!(
        audit.contains("not a fast-forward"),
        "the refusal has to be on the record: {audit}"
    );

    // The same pair the other way round is a fast-forward and has to land.
    let reply = push(&g1, &g2, "feature");
    assert!(
        reply.contains("ok refs/heads/feature"),
        "a descendant must be accepted: {reply}"
    );
    let conn = crate::store::open_db(&d).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn, "feature")
            .unwrap()
            .as_deref(),
        Some(c2.id.as_str()),
        "the accepted push has to move the branch"
    );

    let _ = std::fs::remove_dir_all(&d);
}

fn shallow_oid(n: u8) -> String {
    format!("{:040x}", n)
}

fn shallow_tree(blob: &str) -> Vec<u8> {
    let mut body = b"100644 f\0".to_vec();
    body.extend_from_slice(&hex::decode(blob).unwrap());
    body
}

fn shallow_commit(tree: &str, parent: Option<&str>) -> Vec<u8> {
    let mut body = format!("tree {tree}\n");
    if let Some(parent) = parent {
        body.push_str(&format!("parent {parent}\n"));
    }
    body.push_str("author a <a@b> 0 +0000\ncommitter a <a@b> 0 +0000\n\nmsg\n");
    body.into_bytes()
}

/// Three commits, each with its own tree and blob, so an object count names what was sent.
fn shallow_fixture() -> Vec<Entry> {
    let (c1, c2, c3) = (shallow_oid(0x11), shallow_oid(0x12), shallow_oid(0x13));
    let (t1, t2, t3) = (shallow_oid(0x21), shallow_oid(0x22), shallow_oid(0x23));
    let (b1, b2, b3) = (shallow_oid(0x31), shallow_oid(0x32), shallow_oid(0x33));
    vec![
        Entry {
            sha: c1.clone(),
            kind: 1,
            body: shallow_commit(&t1, None),
        },
        Entry {
            sha: c2.clone(),
            kind: 1,
            body: shallow_commit(&t2, Some(&c1)),
        },
        Entry {
            sha: c3.clone(),
            kind: 1,
            body: shallow_commit(&t3, Some(&c2)),
        },
        Entry {
            sha: t1.clone(),
            kind: 2,
            body: shallow_tree(&b1),
        },
        Entry {
            sha: t2.clone(),
            kind: 2,
            body: shallow_tree(&b2),
        },
        Entry {
            sha: t3.clone(),
            kind: 2,
            body: shallow_tree(&b3),
        },
        Entry {
            sha: b1,
            kind: 3,
            body: b"one\n".to_vec(),
        },
        Entry {
            sha: b2,
            kind: 3,
            body: b"two\n".to_vec(),
        },
        Entry {
            sha: b3,
            kind: 3,
            body: b"three\n".to_vec(),
        },
    ]
}

fn pack_object_count(pack: &[u8]) -> u32 {
    u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]])
}

#[test]
fn a_depth_one_pack_ends_at_the_tip_and_names_it_shallow() {
    let tip = shallow_oid(0x13);
    let plan = shallow_pack(shallow_fixture(), std::slice::from_ref(&tip), &[], 1, &[]).unwrap();
    assert_eq!(
        plan.shallow,
        vec![tip],
        "the tip is the boundary at depth one"
    );
    assert!(plan.unshallow.is_empty());
    // The tip commit, its tree and its blob. The parent commit is what shallow means to leave out.
    assert_eq!(pack_object_count(&plan.pack), 3);
}

#[test]
fn a_depth_two_pack_keeps_one_parent_and_cuts_the_second() {
    let plan = shallow_pack(shallow_fixture(), &[shallow_oid(0x13)], &[], 2, &[]).unwrap();
    assert_eq!(plan.shallow, vec![shallow_oid(0x12)]);
    assert_eq!(
        pack_object_count(&plan.pack),
        6,
        "two commits, two trees, two blobs"
    );
}

#[test]
fn a_depth_past_the_history_has_no_boundary() {
    let plan = shallow_pack(shallow_fixture(), &[shallow_oid(0x13)], &[], 9, &[]).unwrap();
    assert!(plan.shallow.is_empty(), "a full history has nothing to cut");
    assert_eq!(pack_object_count(&plan.pack), 9);
}

#[test]
fn deepening_unshallows_a_boundary_the_client_already_has() {
    let old = shallow_oid(0x12);
    let plan = shallow_pack(
        shallow_fixture(),
        &[shallow_oid(0x13)],
        &[],
        9,
        std::slice::from_ref(&old),
    )
    .unwrap();
    assert!(plan.shallow.is_empty());
    assert_eq!(plan.unshallow, vec![old]);
}

#[test]
fn a_have_is_not_sent_back_in_a_shallow_pack() {
    // The client holds the middle commit and asks for depth one; only the tip's objects travel.
    let plan = shallow_pack(
        shallow_fixture(),
        &[shallow_oid(0x13)],
        &[shallow_oid(0x12)],
        1,
        &[],
    )
    .unwrap();
    assert_eq!(plan.shallow, vec![shallow_oid(0x13)]);
    assert_eq!(pack_object_count(&plan.pack), 3);
}

#[test]
fn a_shallow_have_does_not_hide_the_parent_it_was_asked_for() {
    // The client's only commit is its shallow boundary. Walking through that boundary while
    // subtracting haves would remove the parent the deepening was asked to bring, and the pack
    // would be empty while the shallow lines said otherwise.
    let tip = shallow_oid(0x13);
    let plan = shallow_pack(
        shallow_fixture(),
        std::slice::from_ref(&tip),
        std::slice::from_ref(&tip),
        2,
        std::slice::from_ref(&tip),
    )
    .unwrap();
    assert_eq!(plan.unshallow, vec![tip]);
    assert_eq!(plan.shallow, vec![shallow_oid(0x12)]);
    assert_eq!(
        pack_object_count(&plan.pack),
        3,
        "the parent commit, its tree and its blob are the deepening"
    );
}

#[test]
fn a_wanted_blob_survives_the_filter_that_omitted_it() {
    // A partial clone's lazy fetch names the blob it is missing and still carries `filter blob:none`.
    // Applying the filter to an explicit want would answer the exact request with nothing.
    let wanted = Entry {
        sha: "a".repeat(40),
        kind: 3,
        body: b"alpha".to_vec(),
    };
    let other = Entry {
        sha: "b".repeat(40),
        kind: 3,
        body: b"beta".to_vec(),
    };
    let filter = ObjectFilter::BlobNone;
    assert!(!filter_keeps(&wanted, Some(&filter), &[]));
    assert!(filter_keeps(
        &wanted,
        Some(&filter),
        std::slice::from_ref(&wanted.sha)
    ));
    assert!(!filter_keeps(
        &other,
        Some(&filter),
        std::slice::from_ref(&wanted.sha)
    ));
}

#[test]
fn a_blob_limit_keeps_small_blobs_and_drops_large_ones() {
    let small = Entry {
        sha: "c".repeat(40),
        kind: 3,
        body: vec![0; 10],
    };
    let large = Entry {
        sha: "d".repeat(40),
        kind: 3,
        body: vec![0; 2048],
    };
    let filter = ObjectFilter::BlobLimit(1024);
    assert!(filter_keeps(&small, Some(&filter), &[]));
    assert!(!filter_keeps(&large, Some(&filter), &[]));
}
