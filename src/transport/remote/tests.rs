//! The tests for this module, kept beside the code rather than under it.

use super::*;
use crate::repo::commit_one;
use crate::repo::tests::commit_files;
use crate::store::tests::mem_db;

fn empty_bundle_with_branch(branch: &str) -> Bundle {
    Bundle {
        branch: branch.to_string(),
        head: None,
        changesets: Vec::new(),
        objects: Vec::new(),
        binaries: Vec::new(),
        versions: Vec::new(),
        files: Vec::new(),
        hashes: Vec::new(),
        shallow_root: None,
        snapshot: Vec::new(),
        deltas: Vec::new(),
    }
}

#[test]
fn bundle_write_to_round_trips_a_large_bundle() {
    let mut b = empty_bundle_with_branch("main");
    for i in 0..1500 {
        b.objects
            .push((format!("{i:064x}"), format!("object body {i}\n")));
    }
    let mut wire = Vec::new();
    b.write_to(&mut wire).unwrap();
    let back = Bundle::decode(&wire).unwrap();
    assert_eq!(back.objects, b.objects);
}

#[test]
fn parallel_bundle_reads_every_object_in_order() {
    let dir =
        crate::support::scratch::scratch("gesta-parallel-bundle").expect("a scratch directory");
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&dir).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs1','m','a',1,'committed',NULL,'main')",
        [],
    )
    .unwrap();
    let mut expected = Vec::new();
    for i in 0..600 {
        let content = format!("file {i}\n");
        let h = put_object(&conn, &content).unwrap();
        let path = format!("f{i}.txt");
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES('cs1',?1,NULL,?2)",
            params![path, h],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES(?1,1,?2,'cs1',1)",
            params![path, h],
        )
        .unwrap();
        expected.push((h, content));
    }
    conn.execute(
        "INSERT INTO branches(name,head,created_at) VALUES('main','cs1',1)",
        [],
    )
    .unwrap();
    expected.sort();
    let bundle = build_bundle(&conn, "main", &HashSet::new()).unwrap();
    assert_eq!(bundle.objects, expected);

    // Force the parallel path even on a single-core runner: four workers and enough
    // hashes that a test which silently used the serial branch would not cover it.
    let hashes: Vec<String> = expected.iter().map(|(h, _)| h.clone()).collect();
    let parallel = collect_bundle_objects_parallel(&conn, &hashes, &HashSet::new(), 4).unwrap();
    let got: Vec<(String, String)> = parallel
        .into_iter()
        .map(|item| match item {
            BundledObject::Text(hash, content) => (hash, content),
            BundledObject::Delta(..) | BundledObject::Binary(..) => {
                panic!("this fixture has no deltas or binaries")
            }
        })
        .collect();
    assert_eq!(got, expected);

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn apply_refuses_a_branch_name_the_wire_made_carryable() {
    // #439. `branch_create` is documented as "the one door every writer goes through", and it is
    // not: `apply_bundle_opts` writes `branches.name` straight from a decoded bundle. `decode`
    // accepts a branch field holding the two characters backslash and `n`, because on the wire
    // that IS one token, and the decoder then restores the real newline - so a hand-crafted
    // bundle wrote a branch with a newline in its name into the receiving database.
    //
    // The rule now lives in `check_branch_name`, called from both doors. This drives the second
    // door with the Bundle that `decode` would have produced, and asserts nothing was written
    // before the check: the refusal has to come before the INSERT, not roll it back after.
    let dir = crate::support::scratch::scratch("gesta-439").expect("a scratch directory");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(dir.join(".gesta")).ok();
    let conn = crate::store::open_db(&dir).unwrap();
    crate::store::init_schema(&conn).unwrap();

    let mut b = empty_bundle_with_branch("placeholder");
    b.branch = "bad\nname".to_string();
    let err = apply_bundle(&conn, &b)
        .expect_err("a branch name holding a newline must not land in the database");
    let msg = format!("{err}");
    assert!(
        msg.contains("control character"),
        "the refusal has to name the reason, got: {msg}"
    );
    let landed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM branches WHERE name LIKE 'bad%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        landed, 0,
        "nothing may be written before the name is checked"
    );

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_branch_name_carrying_a_newline_cannot_inject_records() {
    // #282: `branch` was the one caller-controlled field written raw into the bundle text, and
    // decode splits on lines and matches each line by its first tab-separated column. A branch
    // containing a newline therefore forged whole records in the receiver's database on pull.
    //
    // The forged head is the cheapest demonstration: the last `head` line wins, so a branch of
    // `x\nhead\t<sha>` silently replaces the head the receiver applies.
    let forged = "x\nhead\tdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    let b = empty_bundle_with_branch(forged);

    // Encoding escapes it, so what goes on the wire has one branch line and one head line only.
    // `encode` returns zlib bytes, so the text has to be inflated before it can be read.
    let wire = b.encode().unwrap();
    let text = String::from_utf8(
        crate::store::inflate_capped(ZlibDecoder::new(&wire[..]), crate::store::MAX_INFLATED)
            .expect("encode must produce a valid zlib stream"),
    )
    .expect("bundle text must be UTF-8");
    let branch_lines = text.lines().filter(|l| l.starts_with("branch\t")).count();
    let head_lines = text.lines().filter(|l| l.starts_with("head\t")).count();
    assert_eq!(
        branch_lines, 1,
        "the branch must occupy exactly one line: {text}"
    );
    assert_eq!(
        head_lines, 1,
        "an injected head record must not appear: {text}"
    );

    // And the value survives a round trip as itself, not as two records.
    let back = Bundle::decode(&wire).expect("a bundle this build wrote must decode");
    assert_eq!(back.branch, forged, "the escaping must be reversible");
    assert!(
        back.head.is_none(),
        "the forged head must not have been taken as the bundle head: {:?}",
        back.head
    );
}

#[test]
fn a_bundle_from_an_old_server_with_a_multi_line_branch_is_refused() {
    // The fix has two halves because the escape only protects bundles this build wrote. A server
    // running an older build still writes the branch raw, so by the time `lines()` runs the
    // branch name has already become two records.
    //
    // The shape of the attack matters. `encode` always writes a head line, so a branch of
    // `x\nhead\t<chosen>` produces TWO head records: the injected one, then the real one. That
    // is what makes the framing check sound: a legitimate bundle has exactly one of each, and
    // the forger cannot produce a bundle that has one of each while also smuggling a record.
    let plain = b"gesta-bundle 1\n\
branch\tx\n\
head\t1111111111111111111111111111111111111111\n\
head\t2222222222222222222222222222222222222222\n\
end\n";
    let mut raw = Vec::new();
    {
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let mut e = ZlibEncoder::new(&mut raw, flate2::Compression::default());
        e.write_all(plain).unwrap();
        e.finish().unwrap();
    }
    let err = match Bundle::decode(&raw) {
        Ok(b) => panic!(
            "a bundle carrying two head records was accepted with branch {:?} and head {:?}",
            b.branch, b.head
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("more than one head record"),
        "the refusal must name the framing problem: {err}"
    );
}

#[test]
fn a_forged_branch_cannot_smuggle_a_changeset_row() {
    // The other half of #282: an injected `cs` row put a changeset with attacker-chosen id,
    // author, message and parent into the victim's database on pull. The path checks at the end
    // of decode cover fv/cf/sn and never looked at cs, so this went in unexamined.
    //
    // The duplicate-record rule does not catch it on its own - `cs` rows are many by design -
    // which is why the branch is validated where it enters (`create_changeset_from_json`) and
    // escaped where it leaves (`encode`). This test pins the escape so a later change cannot
    // quietly drop it and let the row through again.
    let forged_branch = "x\ncs\tdeadbeef\t0\tmallory\tsteal everything\t-\t-";
    let b = empty_bundle_with_branch(forged_branch);
    let wire = b.encode().unwrap();

    // Whatever this build writes must decode back to exactly one branch and no changesets.
    let back = Bundle::decode(&wire).expect("our own bundle must decode");
    assert_eq!(back.branch, forged_branch);
    assert!(
        back.changesets.is_empty(),
        "the escaped branch must not have become a changeset row: {} row(s)",
        back.changesets.len()
    );
}

#[test]
fn a_plain_branch_name_is_untouched_by_the_escape() {
    // The escape must not change what an ordinary bundle looks like on the wire, or every
    // existing test that inspects the text, and every old client, sees a different format.
    for name in ["main", "release/1.0", "feat/a-b_c.d"] {
        let b = empty_bundle_with_branch(name);
        let wire = b.encode().unwrap();
        let text = String::from_utf8(
            crate::store::inflate_capped(ZlibDecoder::new(&wire[..]), crate::store::MAX_INFLATED)
                .expect("encode must produce a valid zlib stream"),
        )
        .expect("bundle text must be UTF-8");
        assert!(
            text.contains(&format!("branch\t{}\n", name)),
            "the branch line changed for a plain name: {text}"
        );
        assert_eq!(Bundle::decode(&wire).unwrap().branch, name);
    }
}

#[test]
fn a_bundle_holding_a_climbing_path_is_refused_whole() {
    // #98: the rows a bundle decodes to are applied as they are, and checkout later joins those
    // paths onto the repository root, so `../../etc/x` writes outside it. Refused at decode, which
    // is before any table is touched.
    let b = Bundle {
        branch: "main".into(),
        head: None,
        changesets: Vec::new(),
        objects: Vec::new(),
        binaries: Vec::new(),
        versions: vec![("../../etc/passwd".to_string(), 1, "h".into(), "c".into(), 0)],
        files: Vec::new(),
        hashes: Vec::new(),
        shallow_root: None,
        snapshot: Vec::new(),
        deltas: Vec::new(),
    };
    let wire = b.encode().unwrap();
    let err = match Bundle::decode(&wire) {
        Ok(_) => panic!("a bundle with a climbing path was decoded"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("not inside the repository") && err.contains("../../etc/passwd"),
        "the refusal must name the path: {err}"
    );

    // The same for a changeset file row and for a snapshot row, because all three reach checkout.
    for kind in ["files", "snapshot"] {
        let mut b2 = Bundle {
            branch: "main".into(),
            head: None,
            changesets: Vec::new(),
            objects: Vec::new(),
            binaries: Vec::new(),
            versions: Vec::new(),
            files: Vec::new(),
            hashes: Vec::new(),
            shallow_root: None,
            snapshot: Vec::new(),
            deltas: Vec::new(),
        };
        if kind == "files" {
            b2.files
                .push(("c".into(), "/etc/passwd".into(), None, Some("h".into())));
        } else {
            b2.snapshot.push(("/etc/passwd".into(), "h".into()));
        }
        let w = match b2.encode() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match Bundle::decode(&w) {
            Ok(_) => panic!("a bundle with an absolute {} path was decoded", kind),
            Err(e) => assert!(
                e.to_string().contains("not inside the repository"),
                "{}: {e}",
                kind
            ),
        }
    }

    // An ordinary path is still accepted, so the check does not refuse every bundle.
    let ok = Bundle {
        branch: "main".into(),
        head: None,
        changesets: Vec::new(),
        objects: Vec::new(),
        binaries: Vec::new(),
        versions: vec![("src/main.rs".to_string(), 1, "h".into(), "c".into(), 0)],
        files: Vec::new(),
        hashes: Vec::new(),
        shallow_root: None,
        snapshot: Vec::new(),
        deltas: Vec::new(),
    };
    let w = ok.encode().unwrap();
    assert!(Bundle::decode(&w).is_ok(), "an ordinary bundle must decode");
}

#[test]
fn base64_roundtrips_including_padding_cases() {
    for input in [&b""[..], b"a", b"ab", b"abc", b"abcd", b"hello world!"] {
        let e = enc_base64(input);
        let d = dec_base64(&e).unwrap();
        assert_eq!(d, input.to_vec(), "failed for {:?} -> {:?}", input, e);
    }
}

#[test]
fn field_escaping_survives_real_text() {
    let original = "line one\nline two\ttabbed\\backslash\n";
    let round = dec_str(&enc(original));
    assert_eq!(round, original);
}

#[test]
fn bundle_roundtrips_through_encode_decode() {
    let conn = mem_db();
    let h = put_object(&conn, "alpha\nbeta\n").unwrap();
    conn.execute(
        "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs1','first commit\twith tab','agent',10,'committed',NULL,'main')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','src/a.rs',NULL,?1)",
        params![h],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
             VALUES('src/a.rs',1,?1,'cs1',10)",
        params![h],
    )
    .unwrap();
    conn.execute("UPDATE branches SET head='cs1' WHERE name='main'", [])
        .unwrap();

    let bundle = build_bundle(&conn, "main", &HashSet::new()).unwrap();
    let bytes = bundle.encode().unwrap();
    let back = Bundle::decode(&bytes).unwrap();

    assert_eq!(back.branch, "main");
    assert_eq!(back.head.as_deref(), Some("cs1"));
    assert_eq!(back.changesets.len(), 1);
    assert_eq!(back.changesets[0].message, "first commit\twith tab");
    assert_eq!(back.objects.len(), 1);
    assert_eq!(back.objects[0].1, "alpha\nbeta\n");
}

#[test]
fn push_then_pull_transfers_history_and_objects() {
    let source = mem_db();
    let h = put_object(&source, "content\n").unwrap();
    source
        .execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES('cs1','m','a',1,'committed',NULL,'main')",
            [],
        )
        .unwrap();
    source
        .execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES('cs1','f.txt',NULL,?1)",
            params![h],
        )
        .unwrap();
    source
        .execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES('f.txt',1,?1,'cs1',1)",
            params![h],
        )
        .unwrap();
    source
        .execute("UPDATE branches SET head='cs1' WHERE name='main'", [])
        .unwrap();

    let bundle = build_bundle(&source, "main", &HashSet::new()).unwrap();
    let bytes = bundle.encode().unwrap();
    let back = Bundle::decode(&bytes).unwrap();

    // Receiver starts empty.
    let dest = mem_db();
    let applied = apply_bundle(&dest, &back).unwrap();
    assert_eq!(applied, 1);
    assert_eq!(branch_head(&dest, "main").unwrap().as_deref(), Some("cs1"));
    assert_eq!(get_object(&dest, &h).unwrap(), "content\n");
}

#[test]
fn applying_a_bundle_twice_changes_nothing() {
    let source = mem_db();
    let h = put_object(&source, "x\n").unwrap();
    source
        .execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES('cs1','m','a',1,'committed',NULL,'main')",
            [],
        )
        .unwrap();
    source
        .execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES('f.txt',1,?1,'cs1',1)",
            params![h],
        )
        .unwrap();
    source
        .execute("UPDATE branches SET head='cs1' WHERE name='main'", [])
        .unwrap();

    let bundle = build_bundle(&source, "main", &HashSet::new()).unwrap();
    let dest = mem_db();
    assert_eq!(apply_bundle(&dest, &bundle).unwrap(), 1);
    assert_eq!(
        apply_bundle(&dest, &bundle).unwrap(),
        0,
        "second apply is a no-op"
    );
}

#[test]
fn a_corrupted_object_is_rejected() {
    let mut b = Bundle {
        branch: "main".into(),
        head: None,
        changesets: Vec::new(),
        objects: vec![("0".repeat(64), "tampered".into())],
        binaries: Vec::new(),
        versions: Vec::new(),
        files: Vec::new(),
        hashes: Vec::new(),
        shallow_root: None,
        snapshot: Vec::new(),
        deltas: Vec::new(),
    };
    b.hashes.push("0".repeat(64));
    let dest = mem_db();
    let err = apply_bundle(&dest, &b).unwrap_err().to_string();
    assert!(err.contains("hash check"), "got: {}", err);
}

#[test]
fn bundle_only_sends_what_the_peer_lacks() {
    let conn = mem_db();
    let h1 = put_object(&conn, "one\n").unwrap();
    let h2 = put_object(&conn, "two\n").unwrap();
    for (id, parent, hash, ver) in [("cs1", None, &h1, 1i64), ("cs2", Some("cs1"), &h2, 2)] {
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,'m','a',1,'committed',?2,'main')",
            params![id, parent],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES('f.txt',?1,?2,?3,1)",
            params![ver, hash, id],
        )
        .unwrap();
    }
    conn.execute("UPDATE branches SET head='cs2' WHERE name='main'", [])
        .unwrap();

    let mut have = HashSet::new();
    have.insert("cs1".to_string());
    let b = build_bundle(&conn, "main", &have).unwrap();
    assert_eq!(b.changesets.len(), 1, "peer already has cs1");
    assert_eq!(b.changesets[0].id, "cs2");
    assert!(
        !b.objects.iter().any(|(h, _)| h == &h1),
        "cs1 content not resent"
    );
}
/// A bundle must carry every changeset reachable from the head, in an order a
/// receiver can apply. A depth-first walk happens to work for two commits and
/// starts dropping them for longer histories, so the depth is the point of this
/// test rather than an afterthought.
#[test]
fn a_bundle_carries_the_whole_chain_for_a_long_history() {
    let conn = mem_db();
    let mut parent: Option<String> = None;
    let mut ids = Vec::new();
    for i in 0..12 {
        let id = format!("cs{:02}", i);
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,?2,'a',?3,'pending',?4,'main')",
            params![id, format!("m{}", i), i as i64, parent],
        )
        .unwrap();
        commit_one(&conn, &id).unwrap();
        parent = Some(id.clone());
        ids.push(id);
    }

    let b = build_bundle(&conn, "main", &HashSet::new()).unwrap();
    assert_eq!(
        b.changesets.len(),
        12,
        "the bundle dropped changesets, it carried {}",
        b.changesets.len()
    );
    // Oldest first, so the receiver applies a parent before its child.
    assert_eq!(
        b.changesets.first().map(|c| c.id.clone()),
        Some(ids[0].clone())
    );
    assert_eq!(
        b.changesets.last().map(|c| c.id.clone()),
        Some(ids[11].clone())
    );
    assert_eq!(b.head.as_deref(), Some(ids[11].as_str()));
}
/// Across a merge, a parent can sit deeper than a child on the other side, so
/// reversing a breadth-first walk can emit a child before its own parent. A
/// receiver applying rows in that order fails on a parent it has not seen.
#[test]
fn the_order_puts_every_parent_before_its_child_across_a_merge() {
    // A merge row in the shape the store uses: two parents. Building it
    // directly keeps this about ordering and nothing else.
    let conn = mem_db();
    for (id, p1, p2, ts) in [
        ("base", None, None, 1i64),
        ("left", Some("base"), None, 2),
        ("right", Some("base"), None, 3),
        ("merge", Some("left"), Some("right"), 4),
    ] {
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
                 VALUES(?1,?2,'a',?3,'committed',?4,?5,'main')",
            rusqlite::params![id, format!("m-{}", id), ts, p1, p2],
        )
        .unwrap();
    }

    let reachable = crate::store::ancestors_bfs(&conn, "merge").unwrap();
    assert_eq!(
        reachable.len(),
        4,
        "expected four changesets, got {:?}",
        reachable
    );
    let wanted: HashSet<String> = reachable.into_iter().collect();
    let order = topo_order(&conn, "merge", &wanted).unwrap();

    let mut pos = std::collections::HashMap::new();
    for (i, id) in order.iter().enumerate() {
        pos.insert(id.clone(), i);
    }
    assert_eq!(
        order.len(),
        4,
        "every reachable changeset must be listed, got {:?}",
        order
    );
    for (i, id) in order.iter().enumerate() {
        let (p1, p2) = crate::store::parents_of_public(&conn, id).unwrap();
        for p in [p1, p2].into_iter().flatten() {
            if let Some(pi) = pos.get(&p) {
                assert!(
                    *pi < i,
                    "parent {} of {} came after it in {:?}",
                    p,
                    id,
                    order
                );
            }
        }
    }
    // The merge is last: it depends on both sides.
    assert_eq!(order.last().map(|s| s.as_str()), Some("merge"));
}
/// A chain of deltas must resolve on the receiving side even though the order
/// they appear in is not the order they depend on. Each version here is a delta
/// against the previous one, so applying them in file order works only by luck;
/// the resolver has to run in rounds.
#[test]
fn a_chain_of_deltas_resolves_in_any_order() {
    let src = mem_db();
    // A realistic edit: a fixed body with a few lines rewritten per version. If
    // every line changed, a delta would be the whole file and the store would
    // (correctly) refuse it, which would test nothing here.
    let body = |n: usize| {
        let mut s = String::new();
        for i in 0..4000 {
            if i % 400 == n % 400 {
                s.push_str(&format!("line {} rewritten at version {}\n", i, n));
            } else {
                s.push_str(&format!("line {} stable text that does not change\n", i));
            }
        }
        s
    };

    // Ten versions of one path, each stored against the previous one so the store
    // holds a delta chain. Every version is also recorded as a committed changeset
    // so a bundle built from the branch reaches all of them.
    // The base argument is the previous object's hash, not its content.
    let mut prev_hash: Option<String> = None;
    for v in 0..10 {
        let content = body(v);
        let hash = crate::store::put_object_against(&src, &content, prev_hash.as_deref()).unwrap();
        let id = format!("csver{:02}", v);
        let parent = if v == 0 {
            None
        } else {
            Some(format!("csver{:02}", v - 1))
        };
        src.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,?2,'a',?3,'committed',?4,'main')",
            rusqlite::params![id, format!("v{}", v), v as i64, parent],
        )
        .unwrap();
        src.execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES('f.txt',?1,?2,?3,?4)",
            rusqlite::params![v as i64, hash, format!("csver{:02}", v), v as i64],
        )
        .unwrap();
        src.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,'f.txt',?2,?3)",
            rusqlite::params![format!("csver{:02}", v), prev_hash, hash],
        )
        .unwrap();
        prev_hash = Some(hash);
    }
    crate::store::set_branch_head(&src, "main", "csver09").unwrap();

    let bundle = build_bundle(&src, "main", &HashSet::new()).unwrap();
    assert!(
        !bundle.deltas.is_empty(),
        "ten versions of one file produced no delta at all (objects={}, hashes={})",
        bundle.objects.len(),
        bundle.hashes.len()
    );
    for (hash, base, _) in &bundle.deltas {
        let known = bundle.objects.iter().any(|(h, _)| h == base)
            || bundle.deltas.iter().any(|(h, _, _)| h == base);
        assert!(
            known,
            "delta {} points at base {} which is not in the bundle",
            hash, base
        );
    }

    // Reverse the deltas so a dependency appears after its dependant, then apply.
    let mut shuffled = bundle.clone();
    shuffled.deltas.reverse();
    let wire = shuffled.encode().unwrap();
    let decoded = Bundle::decode(&wire).unwrap();
    let dest = mem_db();
    apply_bundle(&dest, &decoded).unwrap();

    for (hash, _base, _ops) in &bundle.deltas {
        let got = crate::store::get_object(&dest, hash).unwrap();
        let expect = crate::store::get_object(&src, hash).unwrap();
        assert_eq!(got, expect, "rebuilt object {} differs", hash);
    }
    // The newest version must be readable and correct on the receiving side.
    let newest = crate::store::get_object(&dest, &crate::store::hash_content(&body(9))).unwrap();
    assert_eq!(newest, body(9));
}
/// A shallow cut has to keep two things alive: the head snapshot, and every object a
/// surviving delta needs to be resolved. Losing either makes the clone fail, and the
/// first two attempts at this failed on exactly those two points.
#[test]
fn a_shallow_cut_keeps_the_snapshot_and_every_delta_base() {
    let conn = mem_db();
    let body = |n: usize| {
        let mut s = String::new();
        for i in 0..4000 {
            if i % 400 == n % 400 {
                s.push_str(&format!("line {} rewritten at version {}\n", i, n));
            } else {
                s.push_str(&format!("line {} stable text that does not change\n", i));
            }
        }
        s
    };
    let mut prev_hash: Option<String> = None;
    for v in 0..12 {
        let content = body(v);
        let hash = crate::store::put_object_against(&conn, &content, prev_hash.as_deref()).unwrap();
        let id = format!("csh{:02}", v);
        let parent = if v == 0 {
            None
        } else {
            Some(format!("csh{:02}", v - 1))
        };
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,?2,'a',?3,'committed',?4,'main')",
            params![id, format!("v{}", v), v as i64, parent],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES('f.txt',?1,?2,?3,?4)",
            params![v as i64, hash, format!("csh{:02}", v), v as i64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,'f.txt',?2,?3)",
            params![format!("csh{:02}", v), prev_hash, hash],
        )
        .unwrap();
        prev_hash = Some(hash);
    }
    crate::store::set_branch_head(&conn, "main", "csh11").unwrap();

    let full = build_bundle(&conn, "main", &HashSet::new()).unwrap();
    // A snapshot is what makes a shallow clone able to restore the working tree.
    let head_tree = crate::store::tree_at(&conn, "csh11").unwrap();
    let mut with_snapshot = full.clone();
    with_snapshot.snapshot = head_tree.clone();
    let carried: HashSet<String> = with_snapshot
        .objects
        .iter()
        .map(|(h, _)| h.clone())
        .chain(with_snapshot.deltas.iter().map(|(h, _, _)| h.clone()))
        .collect();
    for (path, hash) in &head_tree {
        if !carried.contains(hash) {
            let content = crate::store::get_object(&conn, hash).unwrap();
            with_snapshot.objects.push((hash.to_string(), content));
            let _ = path;
        }
    }

    // A shallow bundle has to carry the whole head snapshot, not only what the surviving
    // changesets mention (#444).
    //
    // The local clone path used `build_bundle` - which passes `None` for the depth, so the
    // snapshot was never filled - and then `truncate_bundle`, which can only preserve a snapshot
    // that is already there. With none, the clone fell through to `restore_worktree`, which
    // writes the files the surviving changesets name. A local `clone --depth 1` therefore
    // produced a repository missing every file an older changeset had created: a broken checkout,
    // not a short history.
    //
    // What this pins, and what it does not: it calls `build_bundle_with_depth` directly, so it
    // proves that function fills the snapshot at a shallow depth. It does **not** catch a caller
    // that stops asking for a depth - reverting `transfer.rs` to `build_bundle` leaves this test
    // green, and the bug comes back. The end-to-end proof is the manual one recorded in the PR:
    // a two-changeset repository whose older change adds `old.txt`, cloned with `--depth 1`,
    // lists both files. Adding a test for the caller would mean running `cmd_clone` against a
    // real directory, which the gate does for the network paths and not for this one.
    let shallow_bundle = build_bundle_with_depth(&conn, "main", &HashSet::new(), Some(1)).unwrap();
    assert_eq!(
        shallow_bundle.changesets.len(),
        1,
        "depth 1 is one changeset"
    );
    assert!(
        !shallow_bundle.snapshot.is_empty(),
        "and the head snapshot travels, which is what lets the clone write files the cut \
             changesets created"
    );
    assert_eq!(
        shallow_bundle.snapshot.len(),
        head_tree.len(),
        "the snapshot is the whole head tree: {} against {}",
        shallow_bundle.snapshot.len(),
        head_tree.len()
    );

    // Depth 0 means the head, on this transport as well as the server's.
    //
    // It used to return the whole bundle here while `build_bundle_with_depth` returned one
    // changeset for the same request, so `clone --depth 0` fetched a head over HTTP and the full
    // history over a local path - with nothing in the output to say which had happened (#443).
    let head_only = truncate_bundle(&with_snapshot, 0).unwrap();
    assert_eq!(
        head_only.changesets.len(),
        1,
        "depth 0 is one changeset, as `build_bundle_with_depth` documents and does"
    );
    assert!(
        head_only.shallow_root.is_some(),
        "and it is a cut, so the boundary is recorded: {:?}",
        head_only.shallow_root
    );
    // Depth 1 is still one, not two: only the zero case was wrong, and the fix must not move the
    // others. Measured against N = 1, 2, 3 on the same bundle.
    for n in 1..=3usize {
        assert_eq!(
            truncate_bundle(&with_snapshot, n).unwrap().changesets.len(),
            n,
            "depth {n} is {n} changesets"
        );
    }

    let cut = truncate_bundle(&with_snapshot, 3).unwrap();
    assert_eq!(cut.changesets.len(), 3);
    assert!(cut.shallow_root.is_some(), "the cut has to be recorded");
    assert_eq!(
        cut.snapshot.len(),
        head_tree.len(),
        "the snapshot must survive the cut"
    );

    // Every surviving delta must be resolvable: its base is present as a whole
    // object or as another delta in the same bundle.
    let present: HashSet<String> = cut
        .objects
        .iter()
        .map(|(h, _)| h.clone())
        .chain(cut.deltas.iter().map(|(h, _, _)| h.clone()))
        .collect();
    for (hash, base, _) in &cut.deltas {
        assert!(
            present.contains(base),
            "delta {} points at base {} which the cut removed",
            hash,
            base
        );
    }
    // And it must apply cleanly on a fresh repository.
    let wire = cut.encode().unwrap();
    let decoded = Bundle::decode(&wire).unwrap();
    let dest = mem_db();
    apply_bundle(&dest, &decoded).unwrap();
    for (_, hash) in &head_tree {
        let got = crate::store::get_object(&dest, hash).unwrap();
        let expect = crate::store::get_object(&conn, hash).unwrap();
        assert_eq!(
            got, expect,
            "an object from the snapshot differs after the cut"
        );
    }
}

#[test]
fn a_depth_larger_than_the_history_changes_nothing() {
    let conn = mem_db();
    commit_files(&conn, "a1", "one", &[("a.txt", "alpha\n")]);
    commit_files(&conn, "a2", "two", &[("a.txt", "beta\n")]);
    let full = build_bundle(&conn, "main", &HashSet::new()).unwrap();
    let same = truncate_bundle(&full, 99).unwrap();
    assert_eq!(same.changesets.len(), full.changesets.len());
    assert!(
        same.shallow_root.is_none(),
        "nothing was cut, so nothing is shallow"
    );
}
/// Deepening adds history below the boundary without moving the head or losing the
/// working tree. It also has to leave the boundary honest: a clone that is still cut
/// must still say so, or a later attempt to take everything reports nothing to do.
#[test]
fn deepening_extends_history_and_updates_the_boundary() {
    let conn = mem_db();
    for v in 0..8 {
        let id = format!("csd{:02}", v);
        let parent = if v == 0 {
            None
        } else {
            Some(format!("csd{:02}", v - 1))
        };
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,?2,'a',?3,'committed',?4,'main')",
            params![id, format!("v{}", v), v as i64, parent],
        )
        .unwrap();
        let content = format!("content of version {}\n", v);
        let hash = crate::store::put_object(&conn, &content).unwrap();
        conn.execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES('f.txt',?1,?2,?3,?4)",
            params![v as i64, hash, format!("csd{:02}", v), v as i64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,'f.txt',NULL,?2)",
            params![format!("csd{:02}", v), hash],
        )
        .unwrap();
    }
    crate::store::set_branch_head(&conn, "main", "csd07").unwrap();

    let full = build_bundle(&conn, "main", &HashSet::new()).unwrap();
    let cut = truncate_bundle(&full, 3).unwrap();
    assert_eq!(cut.changesets.len(), 3);

    // Simulate what deepen does: apply the older rows without moving the head.
    let mut older = cut.clone();
    let keep: Vec<_> = full.changesets[..5].to_vec();
    older.changesets = keep;
    let want: HashSet<String> = older.changesets.iter().map(|c| c.id.clone()).collect();
    older.versions = full
        .versions
        .iter()
        .filter(|(_, _, _, cs, _)| want.contains(cs))
        .cloned()
        .collect();
    older.files = full
        .files
        .iter()
        .filter(|(cs, _, _, _)| want.contains(cs))
        .cloned()
        .collect();
    older.objects = full.objects.clone();
    older.deltas = full.deltas.clone();
    older.hashes = full.hashes.clone();
    older.snapshot = Vec::new();
    older.shallow_root = None;

    let head_before = crate::store::branch_head(&conn, "main").unwrap();
    apply_bundle_opts(&conn, &older, false).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap(),
        head_before,
        "deepening must not move the head"
    );

    let held: i64 = conn
        .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(held, 8, "expected the full chain after applying both parts");

    // The oldest held changeset is csd00, which has no parent, so the boundary is
    // gone entirely.
    let (p1, _) = crate::store::parents_of_public(&conn, "csd00").unwrap();
    assert!(p1.is_none(), "the first changeset has no parent");
}
/// Provenance has to survive the wire, and a bundle written before it existed has to
/// stay readable. Both directions matter: losing the reasoning on a clone defeats the
/// point, and refusing an old archive strands every repository already pushed.
#[test]
fn provenance_travels_and_old_bundles_still_decode() {
    let conn = mem_db();
    commit_files(&conn, "p1", "one", &[("a.txt", "alpha\n")]);
    conn.execute(
        "UPDATE changesets SET session = 'sess-7', intent = 'add the fixture' WHERE id = 'p1'",
        [],
    )
    .unwrap();

    let b = build_bundle(&conn, "main", &HashSet::new()).unwrap();
    assert_eq!(b.changesets.len(), 1);
    assert_eq!(b.changesets[0].session.as_deref(), Some("sess-7"));
    assert_eq!(b.changesets[0].intent.as_deref(), Some("add the fixture"));

    let wire = b.encode().unwrap();
    let back = Bundle::decode(&wire).unwrap();
    assert_eq!(back.changesets[0].session.as_deref(), Some("sess-7"));
    assert_eq!(
        back.changesets[0].intent.as_deref(),
        Some("add the fixture")
    );

    // And it lands in a fresh repository.
    let dest = mem_db();
    apply_bundle(&dest, &back).unwrap();
    let stored: (Option<String>, Option<String>) = dest
        .query_row(
            "SELECT session, intent FROM changesets WHERE id = 'p1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored.0.as_deref(), Some("sess-7"));
    assert_eq!(stored.1.as_deref(), Some("add the fixture"));
}

#[test]
fn a_bundle_without_provenance_still_reads() {
    // The shape an older build wrote: seven fields, no session or intent.
    let text = "gesta-bundle 1\nbranch\tmain\nhead\tp1\n\
cs\tp1\t1\tagent\tone\t-\t-\nend\n";
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(text.as_bytes()).unwrap();
    let wire = enc.finish().unwrap();
    let b = Bundle::decode(&wire).unwrap();
    assert_eq!(b.changesets.len(), 1, "the old row was dropped");
    assert_eq!(b.changesets[0].id, "p1");
    assert!(b.changesets[0].session.is_none());
    assert!(b.changesets[0].intent.is_none());
}
#[test]
fn a_shallow_bundle_carries_the_head_tree_so_the_receiver_can_restore_it() {
    // #285: `build_bundle_with_depth` cut the chain and left `snapshot` empty, so the receiver had
    // only the surviving changesets to replay. `restore_worktree` walks `tree_at`, which sees just
    // those, so every file created by a cut changeset was missing from disk while the clone still
    // printed success.
    //
    // Measured on a three-changeset repository before the fix: `--depth 1` restored 6 of 9 files
    // and said "cloned ... 6 file(s)". The other two clone paths already carried the tree; only
    // the HTTP one did not.
    let conn = mem_db();
    commit_files(&conn, "c1", "first", &[("old.txt", "one\n")]);
    commit_files(&conn, "c2", "second", &[("mid.txt", "two\n")]);
    commit_files(&conn, "c3", "third", &[("new.txt", "three\n")]);

    let bundle = build_bundle_with_depth(&conn, "main", &HashSet::new(), Some(1)).unwrap();
    assert!(
        bundle.shallow_root.is_some(),
        "a depth-1 bundle must be marked shallow, or this is not testing a cut"
    );
    let paths: Vec<&str> = bundle.snapshot.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        paths.len(),
        3,
        "the head tree has three files and all three must travel; got {paths:?}"
    );
    assert!(
        paths.contains(&"old.txt"),
        "the file created by the CUT changeset is the one a replay cannot produce, so it must be \
             in the snapshot; got {paths:?}"
    );

    // And the objects those files need must be in the bundle, or the receiver holds a tree it
    // cannot materialise.
    for (_, hash) in &bundle.snapshot {
        assert!(
            bundle.hashes.iter().any(|h| h == hash),
            "object {hash} is named by the snapshot but not carried by the bundle"
        );
    }

    // A full bundle carries its whole history, so it does not need - and must not pay for - a
    // redundant tree.
    let full = build_bundle_with_depth(&conn, "main", &HashSet::new(), None).unwrap();
    assert!(
        full.snapshot.is_empty(),
        "a bundle with no cut restores the ordinary way and should not carry a snapshot"
    );
}
#[test]
fn applying_a_bundle_without_moving_the_head_keeps_a_local_commit_reachable() {
    // #284: the S3 pull path used `apply_bundle` (move_branch = true), which points the local
    // branch at the remote head. A local commit that was not on the remote then stops being an
    // ancestor of head: it stays in `changesets`, so nothing looks lost, but `log` no longer
    // shows it and a later push does not send it.
    //
    // The local and HTTP pull paths already used `apply_bundle_opts(..., false)` and a real
    // merge. This pins the property those paths depend on, so the S3 path cannot quietly drift
    // back to the moving form.
    let conn = mem_db();
    commit_files(&conn, "shared", "shared base", &[("a.txt", "one\n")]);
    commit_files(&conn, "local", "local only", &[("b.txt", "two\n")]);

    // A bundle from a peer that carries the shared base plus its own commit, and does not know
    // about `local`.
    let peer = mem_db();
    commit_files(&peer, "shared", "shared base", &[("a.txt", "one\n")]);
    commit_files(&peer, "peer", "peer only", &[("c.txt", "three\n")]);
    let bundle = build_bundle(&peer, "main", &HashSet::new()).unwrap();

    let head_before = crate::store::branch_head(&conn, "main").unwrap();
    assert_eq!(head_before.as_deref(), Some("local"));

    apply_bundle_opts(&conn, &bundle, false).unwrap();

    // The incoming history landed.
    let held: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM changesets WHERE id = 'peer'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(held, 1, "the peer's changeset must be stored");

    // And the local head did not move, so `local` is still reachable.
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().as_deref(),
        Some("local"),
        "applying with move_branch = false must leave the head alone"
    );
    let reachable = crate::store::reachable_from(&conn, "main").unwrap();
    assert!(
        reachable.iter().any(|c| c == "local"),
        "a local commit must stay an ancestor of head, got {reachable:?}"
    );

    // The negative, so the property is not taken on faith: the moving form DOES orphan it.
    let conn2 = mem_db();
    commit_files(&conn2, "shared", "shared base", &[("a.txt", "one\n")]);
    commit_files(&conn2, "local", "local only", &[("b.txt", "two\n")]);
    apply_bundle(&conn2, &bundle).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn2, "main")
            .unwrap()
            .as_deref(),
        Some("peer"),
        "move_branch = true points the branch at the remote head"
    );
    let orphaned = crate::store::reachable_from(&conn2, "main").unwrap();
    assert!(
        !orphaned.iter().any(|c| c == "local"),
        "the local commit must be unreachable after a moving apply - this is what #284 reported"
    );
    let still_stored: i64 = conn2
        .query_row(
            "SELECT COUNT(*) FROM changesets WHERE id = 'local'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        still_stored, 1,
        "orphaned, not deleted: the row stays, which is why the bug is silent"
    );
}

/// A source store holding a linear history of `ids`, head on the last one.
fn source_with(ids: &[&str]) -> Connection {
    let conn = mem_db();
    let mut parent: Option<String> = None;
    for id in ids {
        let h = put_object(&conn, &format!("{id}\n")).unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,?1,'a',1,'committed',?2,'main')",
            params![id, parent],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,?2,NULL,?3)",
            params![id, format!("{id}.txt"), h],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_versions(path,version,hash,changeset_id,created_at)
                 VALUES(?1,1,?2,?3,1)",
            params![format!("{id}.txt"), h, id],
        )
        .unwrap();
        parent = Some((*id).to_string());
    }
    conn.execute(
        "UPDATE branches SET head = ?1 WHERE name = 'main'",
        params![parent],
    )
    .unwrap();
    conn
}

fn bundle_of(src: &Connection) -> Bundle {
    let b = build_bundle(src, "main", &HashSet::new()).unwrap();
    let bytes = b.encode().unwrap();
    Bundle::decode(&bytes).unwrap()
}

#[test]
fn a_push_prepared_against_a_head_the_branch_left_writes_nothing() {
    // Two pushers read head a1. The first lands and moves the branch to b1. The second still says
    // "prepared against a1" and must be refused, with its changeset absent: the check happens
    // inside the writing transaction, so there is nothing to roll back afterwards.
    let dest = mem_db();
    apply_bundle_checked(
        &dest,
        &bundle_of(&source_with(&["a1"])),
        HeadExpect::Empty,
        &|_, _| Ok(None),
    )
    .unwrap();
    assert_eq!(
        crate::store::branch_head(&dest, "main").unwrap().as_deref(),
        Some("a1")
    );

    let b = bundle_of(&source_with(&["a1", "b1"]));
    apply_bundle_checked(&dest, &b, HeadExpect::At("a1"), &|_, _| Ok(None)).unwrap();
    assert_eq!(
        crate::store::branch_head(&dest, "main").unwrap().as_deref(),
        Some("b1")
    );

    let stale = bundle_of(&source_with(&["a1", "c1"]));
    let err = apply_bundle_checked(&dest, &stale, HeadExpect::At("a1"), &|_, _| Ok(None))
        .expect_err("a push prepared against a1 must not land once the branch is at b1");
    assert!(
        err.downcast_ref::<HeadMoved>().is_some(),
        "the refusal must be typed so the handler can answer 409, got: {err}"
    );
    assert!(
        format!("{err}").contains("prepared against a1; pull first"),
        "the client has to learn which head it was prepared against, got: {err}"
    );
    assert_eq!(
        crate::store::branch_head(&dest, "main").unwrap().as_deref(),
        Some("b1"),
        "the branch must still be where the push that won left it"
    );
    let landed: i64 = dest
        .query_row("SELECT COUNT(*) FROM changesets WHERE id = 'c1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(landed, 0, "a refused push leaves no changeset behind");
}

#[test]
fn a_push_that_does_not_contain_the_branch_head_writes_nothing() {
    // The client claims the head is b1 and ships a history that does not contain b1: a force push
    // in costume. The expectation matches, so only the fast-forward rule stands in the way, and it
    // has to refuse before the head moves rather than put it back afterwards.
    let dest = mem_db();
    apply_bundle_checked(
        &dest,
        &bundle_of(&source_with(&["a1"])),
        HeadExpect::Empty,
        &|_, _| Ok(None),
    )
    .unwrap();
    apply_bundle_checked(
        &dest,
        &bundle_of(&source_with(&["a1", "b1"])),
        HeadExpect::At("a1"),
        &|_, _| Ok(None),
    )
    .unwrap();

    let divergent = bundle_of(&source_with(&["a1", "d1"]));
    let err = apply_bundle_checked(&dest, &divergent, HeadExpect::At("b1"), &|_, _| Ok(None))
        .expect_err("a head that does not contain b1 must not become the branch");
    assert!(
        format!("{err}").contains("which this push does not contain"),
        "got: {err}"
    );
    assert_eq!(
        crate::store::branch_head(&dest, "main").unwrap().as_deref(),
        Some("b1"),
        "the branch must not move at all"
    );
    let landed: i64 = dest
        .query_row("SELECT COUNT(*) FROM changesets WHERE id = 'd1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(landed, 0, "the refused changeset must not be stored");
}

#[test]
fn a_push_onto_a_branch_that_already_has_a_head_needs_that_head() {
    // Empty expectation is a real expectation, not "no opinion": a client that read an empty
    // branch must not silently overwrite a branch that gained a head in the meantime.
    let dest = mem_db();
    apply_bundle_checked(
        &dest,
        &bundle_of(&source_with(&["a1"])),
        HeadExpect::Empty,
        &|_, _| Ok(None),
    )
    .unwrap();
    let err = apply_bundle_checked(
        &dest,
        &bundle_of(&source_with(&["a1", "b1"])),
        HeadExpect::Empty,
        &|_, _| Ok(None),
    )
    .expect_err("an empty expectation must not be treated as no expectation");
    assert!(
        format!("{err}").contains("prepared against -; pull first"),
        "got: {err}"
    );
    assert_eq!(
        crate::store::branch_head(&dest, "main").unwrap().as_deref(),
        Some("a1")
    );
}

#[test]
fn a_lock_check_runs_under_the_writing_transaction_and_refuses_before_any_write() {
    // A lock taken between a pre-check and the apply must still refuse the bundle. The check is a
    // closure that runs on the same transaction that writes, before any object or ref lands.
    let dest = mem_db();
    apply_bundle_checked(
        &dest,
        &bundle_of(&source_with(&["a1"])),
        HeadExpect::Empty,
        &|_, _| Ok(None),
    )
    .unwrap();
    let b = bundle_of(&source_with(&["a1", "b1"]));
    let err = apply_bundle_checked(&dest, &b, HeadExpect::At("a1"), &|_, _| {
        Ok(Some("src/a.rs is locked by alice".to_string()))
    })
    .expect_err("a lock taken by another owner must refuse the push");
    assert!(
        err.downcast_ref::<LockBlocked>().is_some(),
        "the refusal must be typed, got: {err}"
    );
    assert_eq!(
        crate::store::branch_head(&dest, "main").unwrap().as_deref(),
        Some("a1"),
        "a refused push must not move the branch"
    );
    let landed: i64 = dest
        .query_row("SELECT COUNT(*) FROM changesets WHERE id = 'b1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(landed, 0, "a refused push must write no changeset");
}
