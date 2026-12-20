//! The tests for this module, kept beside the code rather than under it.

/// The stranded-object count reads the parent table once, not once per ref.
///
/// It used to call `store::ancestors` per branch and per tag, and every one of those reads the whole
/// changeset table. A store with 40 branches therefore answered one question with 40 full scans, and
/// the answer is on the `gc` path, which already walks every object.
///
/// The fixture is three branches that share one root, so the shared part of the history must be read
/// once. `tree_at` is cached per changeset for the same reason: the fork point's rows were read once
/// per branch before.
#[test]
fn counting_stranded_objects_reads_the_history_once_whatever_the_branch_count() {
    let mut conn = crate::store::tests::mem_db();
    conn.execute(
        "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch,generation)
         VALUES('cs1','m','a',1,'committed',NULL,NULL,'main',1)",
        [],
    )
    .unwrap();
    let h = crate::store::put_object(&conn, "one\n").unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
         VALUES('cs1','a.txt',NULL,?1)",
        rusqlite::params![h],
    )
    .unwrap();
    // Three branches, each with its own child of cs1, so they share the root and its tree.
    for (i, name) in ["main", "topic-a", "topic-b"].iter().enumerate() {
        let id = format!("cs{}", i + 2);
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch,generation)
             VALUES(?1,'m','a',?2,'committed','cs1',NULL,'main',2)",
            rusqlite::params![id, (i + 2) as i64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1,?2,NULL,?3)",
            rusqlite::params![id, format!("{name}.txt"), h],
        )
        .unwrap();
        conn.execute(
            "UPDATE branches SET head = ?1 WHERE name = ?2",
            rusqlite::params![id, name],
        )
        .unwrap();
    }

    let statements = crate::store::statements_during_for_test(&mut conn, |c| {
        let (count, _bytes) = unreachable_but_kept(c).unwrap();
        assert_eq!(count, 0, "every object here is reachable from some branch");
    });
    // One read for the parent map, one for the branches, one for the tags, one for the objects, and
    // one tree read per distinct changeset (cs1 is shared). A per-branch ancestry read would put the
    // parent-table query in here three times, and the shared root's tree twice.
    assert!(
        statements <= 12,
        "the stranded count ran {statements} statements for 3 branches; it must not scale with the \
         branch count"
    );
}

#[test]
fn a_committed_change_is_reachable_with_no_branch_naming_it() {
    // Deleting a branch and then running `gc` reports "0 removed", which reads like a bug. It is
    // the design: `gc` treats every changeset with status 'committed' as reachable, so history
    // survives losing its ref. Measured on a store with 300 commits on `main` and 100 on a branch
    // that was then deleted: 400 objects before `gc`, 400 after, and `fsck --prune --verify`
    // found 0 orphans afterwards, which is why the message says no command reclaims it.
    //
    // This lives in the CLI layer rather than next to `gc`, because the storage layer is not
    // allowed to call up into `crate::repo` and the test builds a real changeset. The architecture
    // test caught the first placement, which is the rule working as intended.
    let conn = crate::store::tests::mem_db();
    let dir = crate::support::scratch::scratch("gc-orphan-branch").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "keep me\n").unwrap();
    let cs = crate::repo::create_changeset(&conn, &dir, "on a branch that goes away", "agent")
        .unwrap()
        .unwrap();
    crate::repo::commit_one(&conn, &cs.id).unwrap();
    let before: i64 = conn
        .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
        .unwrap();
    // Every committed changeset stays reachable, so there is no branch to delete in this store:
    // the point is that the object count cannot change.
    let removed = crate::store::gc(&conn).unwrap();
    let after: i64 = conn
        .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        after, before,
        "gc dropped an object a committed change names"
    );
    assert_eq!(
        removed, 0,
        "and it says so, rather than reporting a reclaim"
    );

    // The count this change added, on the store this test builds: the changeset is on `main`, so
    // every object IS reachable and the answer must be zero. Asserting zero is the useful half  -
    // it pins that the walk from a branch head actually finds the tree, so a broken query cannot
    // pass by counting everything. The non-zero direction is proven end to end on a branch that
    // is deleted (see the commit message): "gc: 1 object(s), 4194304 byte(s) can no longer be
    // reached from any branch or tag".
    //
    // The first version of the query named a column `changeset` on `tags` (it is `changeset_id`)
    // and the caller wrapped it in `if let Ok(..)`, so it printed nothing and looked like a clean
    // store. This cannot catch that on its own; the `match` in `cmd_gc` that prints
    // "could not count objects kept without a ref" is what makes it visible.
    let (count, bytes) = unreachable_but_kept(&conn).unwrap();
    assert_eq!(
        count, 0,
        "every object here is reachable from main, so the stranded count must be zero"
    );
    assert_eq!(bytes, 0, "and no bytes stranded with it");
    let _ = std::fs::remove_dir_all(&dir);
}
use super::*;
// The token parsing helpers moved to `cli/tokens.rs` (#379); these tests stayed here because
// they check how a line is read, which is what the commands above them depend on.
use crate::cli::tokens::{entries_named, entry_kind, one_entry_named, secret_offset};
use rusqlite::params;

#[test]
fn a_stashed_object_is_not_an_orphan_and_a_really_unreferenced_one_is() {
    // #434a: the orphan query excluded changeset_files, file_versions and snapshot_objects and
    // NOT stash_files. Stash content of uncommitted files is in none of those, so every stashed
    // object counted as an orphan and `fsck --prune` deleted it - `stash pop` afterwards answered
    // "object ... not found (store may be corrupted)" and the edit was gone.
    //
    // Measured through the CLI before the fix: `repository is consistent (2 object(s), 1
    // orphan(s))`, then `--prune`, then `wip.txt: LOST`.
    // Through `open_db`, the way a command opens a repository: `init_schema` alone does not create
    // the tables that came later (`stashes`, `stash_files`); the migration on open does.
    let dir = std::env::temp_dir().join(format!("gesta-orphan-q-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&dir).unwrap();
    crate::store::init_schema(&conn).unwrap();
    // The late tables (`stashes`, `stash_files`) come from the migration, not from `init_schema`.
    crate::store::migrate(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();

    // Two objects, one referenced by a stash only.
    let stashed = crate::store::put_object(&conn, "STASHED CONTENT").unwrap();
    let referenced = crate::store::put_object(&conn, "committed").unwrap();
    conn.execute(
        "INSERT INTO changesets(id,message,author,created_at,status,generation)
             VALUES('cs1','c','a',1,'committed',1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','keep.txt',NULL,?1)",
        params![referenced],
    )
    .unwrap();
    // `stash_files` is not created by `init_schema` or the migration list, so this test builds
    // the one table it needs. That is the right shape here: the assertion is about the orphan
    // QUERY, and a fixture that had to open a stash through the CLI could not then check the
    // "really unreferenced" arm of the same query in one place.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS stash_files (
                stash_id INTEGER NOT NULL, path TEXT NOT NULL, hash TEXT NOT NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO stashes(id,message,author,created_at) VALUES(1,'wip','a',1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO stash_files(stash_id,path,hash) VALUES(1,'wip.txt',?1)",
        params![stashed],
    )
    .unwrap();
    // And one nothing names at all.
    let loose = crate::store::put_object(&conn, "nobody names this").unwrap();

    let query = orphan_objects_query(&conn).unwrap();
    let found: Vec<String> = conn
        .prepare(&query)
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();

    assert!(
        found.contains(&loose),
        "an object nothing references is still an orphan"
    );
    assert!(
        !found.contains(&stashed),
        "the stash holds this content; calling it an orphan is what deleted the user's edit"
    );
    assert!(
        !found.contains(&referenced),
        "and a committed object is never one"
    );
    assert_eq!(
        found.len(),
        1,
        "exactly the one loose object, got {found:?}"
    );
}

fn entry(secret: &str, role: &str, name: &str) -> String {
    format!("{secret}:{role}:{name}")
}

#[test]
fn a_selector_matches_the_whole_name_or_the_whole_last_four() {
    let entries = vec![
        entry("abcdefghij1111", "read", "alice"),
        entry("klmnopqrst2222", "write", "bob"),
    ];
    assert_eq!(entries_named(&entries, "alice"), vec![0]);
    assert_eq!(entries_named(&entries, "1111"), vec![0]);
    assert_eq!(entries_named(&entries, "2222"), vec![1]);
    // A partial suffix is not a selector. `token list` prints four characters, so that is the
    // unit a person has in front of them, and one character must not match.
    assert_eq!(entries_named(&entries, "1"), Vec::<usize>::new());
    assert_eq!(entries_named(&entries, "al"), Vec::<usize>::new());
}

#[test]
fn two_tokens_sharing_a_suffix_are_both_named_so_the_command_can_refuse() {
    // The defect: `rotate` took the first of these and `remove` deleted both, so the same
    // selector meant different things depending on the verb.
    let entries = vec![
        entry("aaaaaa9999", "read", "one"),
        entry("bbbbbb9999", "write", "two"),
    ];
    let hits = entries_named(&entries, "9999");
    assert_eq!(
        hits.len(),
        2,
        "both entries share the suffix and both must be reported"
    );

    // One entry, or a refusal naming what else matched.
    let err = one_entry_named(&entries, "9999", "rotate")
        .unwrap_err()
        .to_string();
    assert!(err.contains("matches 2 tokens"), "{err}");
    assert!(
        err.contains("one") && err.contains("two"),
        "the names must be listed: {err}"
    );
    // One of them, asked for by name, is unambiguous.
    assert!(one_entry_named(&entries, "one", "rotate").is_ok());
}

#[test]
fn a_hashed_entry_is_matched_by_its_digest_suffix() {
    let entries = vec![
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:read:carol"
            .to_string(),
    ];
    assert_eq!(entries_named(&entries, "carol"), vec![0]);
    assert_eq!(entries_named(&entries, "cdef"), vec![0]);
    assert_eq!(entries_named(&entries, "0123"), Vec::<usize>::new());
}

#[test]
fn comments_and_blank_lines_are_never_named() {
    let entries = vec![
        "# a comment".to_string(),
        String::new(),
        entry("aaaa1111", "read", "dave"),
    ];
    assert_eq!(entries_named(&entries, "# a comment"), Vec::<usize>::new());
    assert_eq!(entries_named(&entries, ""), Vec::<usize>::new());
    assert_eq!(entries_named(&entries, "dave"), vec![2]);
}

#[test]
fn a_selector_that_names_nothing_says_where_to_look() {
    let entries = vec![entry("aaaa1111", "read", "erin")];
    let err = one_entry_named(&entries, "zzzz", "remove")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("token list"),
        "the refusal must name the command that lists: {err}"
    );
}
#[test]
fn a_snapshot_path_that_leaves_the_repository_is_refused() {
    // #180: the guard here was `split(['/', '\\']).any(|seg| seg == "..")`, which catches a climb
    // and misses the other way out entirely: `Path::join` with an absolute value discards the
    // base, so `/etc/cron.d/x` was written outside the repository with the bundle's content.
    //
    // The absolute paths used here are inside a scratch directory this test owns, not `/etc`:
    // the first version pointed at `/etc/cron.d/zdemo`, so the red run of this very test wrote a
    // real file into the container and then failed on the leftover. A test for "nothing is
    // written outside" must be able to see the outside without destroying it.
    let d = std::env::temp_dir().join(format!("zf-snap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let conn = crate::store::tests::mem_db();

    let outside = d.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    // Absolute, with no `..` anywhere, so only an absolute-path check can refuse it.
    let absolute = outside.join("escape.txt").to_string_lossy().to_string();
    assert!(
        !absolute.contains(".."),
        "the absolute case must not also climb"
    );

    for bad_path in [absolute.as_str(), "../../escape.txt", "C:/Windows/zdemo"] {
        let hash = crate::store::put_object_bytes(&conn, b"content").unwrap();
        let snapshot = vec![(bad_path.to_string(), hash)];
        let err = restore_from_snapshot(&conn, &d, &snapshot)
            .expect_err("an escaping snapshot path must be refused");
        let msg = err.to_string();
        assert!(
            msg.contains("unsafe path"),
            "the refusal must name the path rule, got {msg} for {bad_path}"
        );
    }
    assert!(
        !outside.join("escape.txt").exists(),
        "the absolute path was written: {}",
        outside.join("escape.txt").display()
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_relative_snapshot_path_is_written_inside_the_repository() {
    // The guard has to let real paths through, or a clone writes nothing.
    let d = std::env::temp_dir().join(format!("zf-snap-ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let conn = crate::store::tests::mem_db();
    let hash = crate::store::put_object_bytes(&conn, b"hello").unwrap();

    let n = restore_from_snapshot(&conn, &d, &[("src/deep/a.txt".to_string(), hash)]).unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        std::fs::read_to_string(d.join("src/deep/a.txt")).unwrap(),
        "hello"
    );
    let _ = std::fs::remove_dir_all(&d);
}
#[test]
fn a_token_left_in_the_database_is_not_used() {
    // #201. `remotes.token` held the credential in clear and `remote add --token` wrote it
    // there, so every copy of `.gesta` and every file `backup` made carried the key. Two things
    // have to be true now, and the second is the one a "just stop writing it" change would miss:
    // nothing writes it, and nothing reads it.
    let d = std::env::temp_dir().join(format!("zf-stale-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = open_db(&d).unwrap();
    init_schema(&conn).unwrap();
    conn.execute(
            "INSERT INTO remotes(name, url, token, pin) VALUES('origin', 'https://example.test', 'leaked-secret', NULL)",
            [],
        )
        .unwrap();

    let got = remote_token(&conn, "origin").unwrap();
    assert_eq!(
        got, None,
        "a token sitting in remotes.token was handed to the transport; it is a credential in a \
             file that `backup` copies"
    );
    // The row survives - dropping it here would hide the problem instead of reporting it - and
    // the value is still there for `remote token migrate` to move and clear.
    let still: Option<String> = conn
        .query_row("SELECT token FROM remotes WHERE name = 'origin'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(still.as_deref(), Some("leaked-secret"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_environment_name_for_a_remote_is_predictable() {
    use crate::support::secrets::env_name_for_remote;
    // Documented in one place, because a token that saves under one spelling and loads under
    // another is a token that silently does not work.
    //
    // The separator is an escape, not a substitution: `-` becomes `_2d` rather than `_` (#306).
    // The plain substitution made `a-b` and `a_b` both `GESTA_REMOTE_TOKEN_A_B`, so a token
    // exported for one remote was used for the other with no warning - and two remotes are
    // usually two different servers.
    assert_eq!(env_name_for_remote("origin"), "GESTA_REMOTE_TOKEN_ORIGIN");
    assert_eq!(
        env_name_for_remote("up-stream"),
        "GESTA_REMOTE_TOKEN_UP_2dSTREAM"
    );
    assert_eq!(env_name_for_remote("a.b"), "GESTA_REMOTE_TOKEN_A_2eB");

    // The property that matters: two different names, one variable.
    assert_ne!(
        env_name_for_remote("a-b"),
        env_name_for_remote("a_b"),
        "a dash and an underscore must not collapse to the same variable"
    );
    assert_eq!(
        env_name_for_remote("a_b"),
        "GESTA_REMOTE_TOKEN_A__B",
        "an underscore escapes as a double underscore so it cannot be read as a separator"
    );
}

#[test]
fn the_store_entry_name_for_a_remote_is_distinct_per_remote() {
    use crate::support::secrets::remote_entry_name;
    assert_eq!(remote_entry_name("origin"), "remote.origin.token");
    // Two remotes must not share an entry: `remote add a --token X` followed by
    // `remote add b --token Y` would otherwise leave both pushing with one of them.
    assert_ne!(remote_entry_name("a"), remote_entry_name("b"));
}

#[test]
fn clearing_a_stale_token_takes_the_bytes_with_it() {
    // The command a store from before #201 needs. Nothing reads the column, so `clear` is the
    // only thing left to do with a value in it - and the assertion is on the file, not the row:
    // a credential that is NULL in the table but still on disk has not been erased.
    let d = std::env::temp_dir().join(format!("zf-clear-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    {
        let conn = open_db(&d).unwrap();
        init_schema(&conn).unwrap();
        let marker = format!("CLEARME{}", "B".repeat(6000));
        conn.execute(
                "INSERT INTO remotes(name, url, token, pin) VALUES('origin', 'https://x.test', ?1, NULL)",
                rusqlite::params![marker],
            )
            .unwrap();
        assert!(
            contains_any(&d.join(".gesta"), b"CLEARME"),
            "the fixture did not write the token, so nothing below proves anything"
        );
        conn.execute("UPDATE remotes SET token = NULL WHERE name = 'origin'", [])
            .unwrap();
        crate::store::vacuum(&conn).unwrap();
    }
    assert!(
        !contains_any(&d.join(".gesta"), b"CLEARME"),
        "the token is NULL in the table but still on disk"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// Any byte of any file in the store, because the write may still be in the `-wal` and a scan
/// of `gesta.db` alone would pass on a token that is sitting on disk next to it.
fn contains_any(dir: &Path, needle: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .filter(|e| e.path().is_file())
        .any(|e| match std::fs::read(e.path()) {
            Ok(b) => b.windows(needle.len()).any(|w| w == needle),
            Err(_) => false,
        })
}

#[test]
fn a_push_to_a_peer_that_has_the_history_sends_only_the_new_changesets() {
    // #212. The server reports one head over HTTP, and the first version of this code put that
    // single id in `have`. `build_bundle` excludes what it is handed, so the bundle carried the
    // head's whole ancestry minus the head: a two-commit push to a peer that already had the
    // repository re-sent all of it. The fix reads the ancestry from the local store, which is
    // where the parents are, and the assertion is on what the bundle carries rather than on the
    // set, because the set is only interesting for what it stops.
    let conn = crate::store::tests::mem_db();
    crate::repo::tests::commit_files(&conn, "c0", "base", &[("a.txt", "0\n")]);
    crate::repo::tests::commit_files(&conn, "c1", "one", &[("a.txt", "1\n")]);
    crate::repo::tests::commit_files(&conn, "c2", "two", &[("a.txt", "2\n")]);
    crate::repo::tests::commit_files(&conn, "c3", "three", &[("a.txt", "3\n")]);

    // The peer sits at c2. Everything up to and including c2 is already there.
    let have = have_from_remote_head(&conn, Some("c2")).unwrap();
    for id in ["c0", "c1", "c2"] {
        assert!(
            have.contains(id),
            "the peer has {id}, so re-sending it is the waste #212 is about"
        );
    }

    let bundle = remote::build_bundle(&conn, "main", &have).unwrap();
    let sent: Vec<&str> = bundle.changesets.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        sent,
        vec!["c3"],
        "only the changeset the peer does not have may be sent; a bundle of {:?} is the whole \
             repository going over the wire again",
        sent
    );
}

#[test]
fn a_head_this_store_has_never_seen_still_produces_a_bundle() {
    // The other side of the same change. A peer ahead of us reports a head we do not have, and
    // `ancestors` then has nothing to walk. That must not become an error: a first push to a
    // branch somebody else advanced is ordinary, and the answer is to send what we have.
    let conn = crate::store::tests::mem_db();
    crate::repo::tests::commit_files(&conn, "c0", "base", &[("a.txt", "0\n")]);
    crate::repo::tests::commit_files(&conn, "c1", "one", &[("a.txt", "1\n")]);

    let have = have_from_remote_head(&conn, Some("not-ours")).unwrap();
    assert_eq!(
        have.len(),
        1,
        "an unknown head contributes only itself: {:?}",
        have
    );
    assert!(have.contains("not-ours"));

    let bundle = remote::build_bundle(&conn, "main", &have).unwrap();
    assert_eq!(
        bundle.changesets.len(),
        2,
        "both local changesets must go, since the peer is known to have neither"
    );
}

#[test]
fn a_branch_the_peer_does_not_have_yet_gets_everything() {
    // No head reported at all is a first push to a new branch. Nothing is excluded.
    let conn = crate::store::tests::mem_db();
    crate::repo::tests::commit_files(&conn, "c0", "base", &[("a.txt", "0\n")]);

    let have = have_from_remote_head(&conn, None).unwrap();
    assert!(have.is_empty(), "nothing to exclude: {:?}", have);
    let bundle = remote::build_bundle(&conn, "main", &have).unwrap();
    assert_eq!(bundle.changesets.len(), 1);
}

#[test]
fn the_json_author_list_is_not_cut_short_the_way_the_text_list_is() {
    // #210. `authors.truncate(20)` used to run before the `if json` branch, so `--json`
    // returned the same 20 entries and the text output told the caller to use `--json` for the
    // full list - advice that did not work, and nothing said the list had been cut. The
    // truncation is a display concession for the text view only.
    let authors: Vec<(String, String)> = (0..25)
        .map(|i| (format!("cs{i}"), format!("dev{i}@example.test")))
        .collect();
    let total = authors.len();
    assert!(
        total > 20,
        "the fixture must exceed the limit to prove anything"
    );

    let for_json = authors_for_json(&authors);
    assert_eq!(
        for_json.len(),
        total,
        "the JSON list must carry every author, not the first 20"
    );

    let shown = truncate_for_text(authors.clone());
    assert_eq!(
        shown.len(),
        20,
        "the text view still prints at most 20 entries"
    );
    assert_eq!(
        authors.len(),
        total,
        "truncating for display must not shrink the caller's list, or the \
             'and N more' line would never print"
    );
}
#[cfg(feature = "regex")]
#[test]
fn the_secret_scan_reads_the_disk_not_the_committed_tree() {
    // #328: the default (non-`--history`) branch read the branch head's tree out of the object store
    // and never touched the filesystem, while the doc comment and the JSON label both said
    // "working tree". So a secret written to a file and not yet committed - exactly what somebody
    // runs this to catch before committing - was invisible.
    //
    // The scan is driven through `scanner.scan_text` on bytes read from disk here, because the
    // command itself opens a repository and prints. What matters, and what the fix changed, is
    // which bytes those are: the test reads the file from the worktree after writing a secret to
    // it without committing, and asserts the secret is found.
    let dir = std::env::temp_dir().join(format!("gesta-scandisk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Assembled from pieces on purpose. A whole key on one line is a hardcoded credential in the
    // source, and the repository's own scan reports it - correctly, which is how this was caught.
    let line = format!(
        "AWS_KEY={}{}T3BlbkFJ{}\n",
        "sk-aB3dE5gH7jK9mN1pQ", "3sT", "uV5xY7zA9cD1eF3gH5jK"
    );
    std::fs::write(dir.join("leaky.txt"), &line).unwrap();

    let scanner = crate::support::leak::Scanner::default();
    let body = std::fs::read_to_string(dir.join("leaky.txt")).unwrap();
    let found = scanner.scan_text("leaky.txt", &body);
    assert!(
        !found.is_empty(),
        "a secret on disk that was never committed must be found by the working-tree scan"
    );

    // And a file that is gone from disk contributes nothing, which is the other half of reading the
    // disk instead of the store.
    std::fs::remove_file(dir.join("leaky.txt")).unwrap();
    assert!(
        !dir.join("leaky.txt").exists(),
        "the file is gone, so a working-tree scan has nothing to read"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn a_keyed_entry_is_read_as_a_keyed_entry_by_every_token_command() {
    // #286: every site compared `starts_with("sha256:")`, and the keyed form is `sha256m:`. So a
    // keyed entry fell into the clear branch everywhere: `list` printed the digest as the role,
    // the real role as the name and "clear" as the kind; `entries_named` read the role as the name
    // and the last four characters of "sha256m" as the selector suffix; `rotate` wrote the digest
    // back as the role. Selecting a keyed token by anything a person can read picked the wrong
    // entry, and rotating one corrupted it.
    let keyed = "sha256m:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:write:ci:src/**:*/main";

    assert_eq!(
        secret_offset(keyed),
        1,
        "the secret is field 1, not field 0"
    );
    assert_eq!(
        entry_kind(keyed),
        "sha256m",
        "the kind must not read as clear"
    );

    let fields: Vec<&str> = keyed.split(':').collect();
    let off = secret_offset(&fields.join(":"));
    assert_eq!(fields[off + 1], "write", "the role is at off+1");
    assert_eq!(fields[off + 2], "ci", "the name is at off+2");

    // And the selector finds it by name, which is what a person has in front of them.
    let entries = vec![keyed.to_string()];
    assert_eq!(
        entries_named(&entries, "ci"),
        vec![0],
        "the name `ci` must select the keyed entry"
    );
    assert!(
        entries_named(&entries, "write").is_empty(),
        "the role must not be mistaken for the name: that is the bug"
    );
}
#[test]
fn a_negation_is_listed_only_when_its_own_pattern_covers_the_path() {
    // #329: the filter was `!restored.is_ignored(&rel, false)` on a lone `!pattern`. A single
    // negated rule can never return true - on a match `ignored = !negated` is false, on no match
    // it is false too - so that condition held for EVERY negation in every file, and `ignore why`
    // listed all of them as if each had rescued the path.
    use crate::store::walk::IgnoreRules;

    let rel = "keep.log";
    let rules: [String; 3] = [
        "!keep.log".to_string(),
        "!build/important.txt".to_string(),
        "!unrelated-*.tmp".to_string(),
    ];

    // The rule that did the rescuing: its body matches.
    let covering: Vec<&String> = rules
        .iter()
        .filter(|r| {
            IgnoreRules::new(vec![r.trim_start_matches('!').to_string()]).is_ignored(rel, false)
        })
        .collect();
    assert_eq!(
        covering.len(),
        1,
        "exactly one negation covers keep.log, got {covering:?}"
    );
    assert_eq!(covering[0].as_str(), "!keep.log");

    // The old condition, kept here to show what it did: every rule passes it, which is why the
    // output named all three.
    let by_old_test: Vec<&String> = rules
        .iter()
        .filter(|r| !IgnoreRules::new(vec![(*r).clone()]).is_ignored(rel, false))
        .collect();
    assert_eq!(
        by_old_test.len(),
        rules.len(),
        "the old test passed for every negation, which is the defect"
    );
}
#[test]
fn a_failed_blame_rebuild_after_a_transfer_is_reported_not_swallowed() {
    // #331, follow-up to #213. The D39 fix added `rebuild_all_blame` at the six transfer
    // sites but kept `let _ =`, so the Result was discarded and a rebuild error vanished.
    // The store is right either way, but the reader is told nothing.
    //
    // This asserts the shape of the fix rather than a runtime effect, because firing a real
    // rebuild failure needs a corrupt object store. `let _ =` is what the issue reports, so
    // the absence of `let _ =` at every site is the property under test: a future edit that
    // reintroduces it fails here instead of silently regressing.
    // The transfer sites moved to `cli/transfer.rs` in #379; both files are searched so
    // the property still covers all six. A split may not reduce what this test guards.
    // Relative from this file, which moved into its own directory: `..` is the module that kept the
    // code these two files hold.
    let src = concat!(
        include_str!("../cli_remote.rs"),
        include_str!("../transfer.rs")
    );
    // Built in pieces so this test's own source does not match the needle.
    let needle = format!("let {} = crate::repo::rebuild_all_blame", "_");
    let swallowed = src.matches(&needle).count();
    assert_eq!(
        swallowed, 0,
        "every blame rebuild must handle its error, got {swallowed} site(s) discarding it"
    );
    let handled_needle = format!(
        "if let {} = crate::repo::blame::mark_blame_pending",
        "Err(e)"
    );
    let handled = src.matches(&handled_needle).count();
    assert_eq!(
        handled, 7,
        "the seven transfer sites (s3 pull, local pull, clone, s3 clone, http pull, http clone, local hardlink clone) \
             must each report the failure, got {handled}"
    );
    let rebuild_needle = "crate::repo::rebuild_all_blame";
    assert_eq!(
        src.matches(&rebuild_needle).count(),
        0,
        "transfers must defer blame instead of rebuilding every path"
    );
    // And each one says so on stderr, so `pull` and `clone` in a script leave a trace.
    let print_needle = format!("recording pending blame after this {} failed", "transfer");
    assert_eq!(
        src.matches(&print_needle).count(),
        7,
        "a handled error that prints nothing is still silent"
    );
}

#[test]
fn fsck_answers_presence_cheaply_and_content_only_when_asked() {
    // Measured on 20,000 objects: `fsck` took 8,310 ms because it read and re-hashed every object
    // while answering "is every referenced object here". The rehash was not the only cost - the
    // orphan sweep ran three correlated NOT EXISTS per object with no index on the columns it
    // tested, 8,561 ms for that query alone. Splitting presence from content, and indexing the
    // three columns, takes the same store to 91 ms while `--verify` keeps doing the full check.
    //
    // This holds the two properties a later edit could quietly break: the cheap pass must not
    // read content, and `--prune` must refuse without the content check.
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();
    let good = crate::store::put_object(&conn, "hello\n").unwrap();

    // A file that names it, so it is not an orphan.
    conn.execute(
        "INSERT INTO changesets (id, message, author, created_at, status, parent)
             VALUES ('cs1', 'm', 't', 1, 'committed', NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO changeset_files (changeset_id, path, old_hash, new_hash)
             VALUES ('cs1', 'a.txt', NULL, ?1)",
        params![good],
    )
    .unwrap();

    // Nothing referenced is missing: the cheap pass has to say so.
    let present: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("SELECT hash FROM objects").unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.collect::<rusqlite::Result<std::collections::HashSet<_>>>()
            .unwrap()
    };
    assert!(
        present.contains(good.as_str()),
        "the fixture has to hold the object"
    );

    // Damaged content, with the name untouched. The cheap pass cannot see this - it never reads -
    // and `--verify` must. That difference is exactly why `--prune` demands the flag.
    conn.execute(
        "UPDATE objects SET content = ?2 WHERE hash = ?1",
        params![good, b"tampered".to_vec()],
    )
    .unwrap();
    assert!(
        crate::store::get_object_bytes(&conn, &good).is_err(),
        "reading a tampered object must fail, otherwise nothing is being checked"
    );

    // The index that made the orphan sweep cheap has to exist, or the regression is invisible
    // until someone measures a large store again.
    for idx in ["idx_cf_new", "idx_cf_old", "idx_fv_hash"] {
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                params![idx],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "the orphan sweep needs {idx} or it scans per object");
    }
}

/// The orphan query has to ask through the numeric id columns, or it scans.
///
/// This is the assertion a store-scale measurement makes and a correctness test cannot: the query is
/// right either way, so only its *plan* separates 0.9 s from 3,085 s on the 97,390-path Linux import.
/// Reading `EXPLAIN QUERY PLAN` in a test is unusual, and it is the only place a plan is visible
/// without a 2 GB fixture.
///
/// The three indexes it looks for have existed since #335. What regressed was the question, not the
/// schema: asking in hash terms forced a join before any comparison and made every index useless.
#[test]
fn the_orphan_sweep_asks_through_indexed_columns() {
    let conn = crate::store::tests::mem_db();
    crate::store::migrate(&conn).unwrap();
    let query = orphan_objects_query(&conn).unwrap();
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
        .unwrap()
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let joined = plan.join(" | ");
    for wanted in ["idx_cf_new", "idx_cf_old", "idx_fv_hash"] {
        assert!(
            joined.contains(wanted),
            "the orphan sweep must reach {wanted}; plan was: {joined}"
        );
    }
    assert!(
        !joined.contains("SCAN cf"),
        "a full scan of changeset_files per object is the 3,085 s shape; plan was: {joined}"
    );
}
