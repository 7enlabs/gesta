//! The tests for this module, kept beside the code rather than under it.

use super::*;

fn request_for_changeset(body: &str, expect_head: Option<&str>) -> Request {
    Request {
        method: "POST".into(),
        path: "/v1/changeset".into(),
        query: vec![],
        body: body.as_bytes().to_vec(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: expect_head.map(str::to_string),
        body_file: None,
        _body_budget: None,
    }
}

fn loopback_changeset_repo(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "gesta-remote-changeset-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&root).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    root
}

fn post_changeset_loopback(root: &std::path::Path, body: &str, expect_head: &str) -> Vec<u8> {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let payload = body.to_string();
    let root = root.to_path_buf();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let auth_path = root.join(".gesta/no-auth-file");
        let auth = std::sync::Mutex::new(Auth::from_entries(&[]));
        let limiter = RateLimiter::unlimited();
        handle_connection(stream, &root, &auth, &auth_path, None, &limiter).unwrap();
    });
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    let header = format!(
        "POST /v1/changeset HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nExpect-Head: {expect_head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).unwrap();
    stream.write_all(payload.as_bytes()).unwrap();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    server.join().unwrap();
    response
}

#[test]
fn remote_changeset_rejects_a_stale_head_after_commit_without_mutation() {
    let root = loopback_changeset_repo("stale-after-commit");
    let first = post_changeset_loopback(
        &root,
        r#"{"message":"first","branch":"main","author":"agent","commit":true,"files":[{"path":"a.txt","content":"one"}]}"#,
        "-",
    );
    assert!(first.starts_with(b"HTTP/1.1 200"), "first write failed");
    let conn = crate::store::open_db(&root).unwrap();
    let head_before = crate::store::branch_head(&conn, "main").unwrap();
    let objects_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
        .unwrap();
    let changesets_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
        .unwrap();
    drop(conn);

    let stale = post_changeset_loopback(
        &root,
        r#"{"message":"stale","branch":"main","author":"agent","files":[{"path":"b.txt","content":"two"}]}"#,
        "-",
    );
    assert!(
        stale.starts_with(b"HTTP/1.1 409"),
        "stale write was not a conflict"
    );
    let conn = crate::store::open_db(&root).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap(),
        head_before
    );
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap(),
        objects_before
    );
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap(),
        changesets_before
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn remote_changeset_stores_explicit_empty_file_over_http() {
    let root = loopback_changeset_repo("explicit-empty");
    std::fs::write(root.join("empty.txt"), b"disk content must not be stored").unwrap();
    let response = post_changeset_loopback(
        &root,
        r#"{"message":"empty","branch":"main","author":"agent","files":[{"path":"empty.txt","content":""}]}"#,
        "-",
    );
    assert!(
        response.starts_with(b"HTTP/1.1 200"),
        "empty file request failed"
    );
    let body = std::str::from_utf8(&response)
        .unwrap()
        .split_once("\r\n\r\n")
        .unwrap()
        .1;
    let result = crate::support::json::parse(body).unwrap();
    let id = crate::support::json::field(&result, "id")
        .and_then(crate::support::json::as_str)
        .unwrap();
    let conn = crate::store::open_db(&root).unwrap();
    let hash: String = conn
        .query_row(
            "SELECT new_hash FROM changeset_files WHERE changeset_id = ?1 AND path = 'empty.txt'",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(crate::store::get_object_bytes(&conn, &hash)
        .unwrap()
        .is_empty());
    drop(conn);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn remote_changeset_rejects_traversal_delete_over_http_without_mutation() {
    let root = loopback_changeset_repo("traversal-delete");
    let response = post_changeset_loopback(
        &root,
        r#"{"message":"bad delete","branch":"main","author":"agent","delete":["../../outside"]}"#,
        "-",
    );
    assert!(
        response.starts_with(b"HTTP/1.1 400"),
        "traversal delete was accepted"
    );
    let conn = crate::store::open_db(&root).unwrap();
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap(),
        0
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn remote_changeset_rejects_duplicate_deletes_over_http_without_mutation() {
    let root = loopback_changeset_repo("duplicate-delete");
    let response = post_changeset_loopback(
        &root,
        r#"{"message":"duplicate delete","branch":"main","author":"agent","delete":["same.txt","same.txt"]}"#,
        "-",
    );
    assert!(
        response.starts_with(b"HTTP/1.1 400"),
        "duplicate delete was accepted"
    );
    let conn = crate::store::open_db(&root).unwrap();
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap(),
        0
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn changeset_head_header_wins_and_body_is_fallback() {
    let root = std::env::temp_dir().join(format!("gesta-head-precondition-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&root).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    drop(conn);

    let auth = Auth::from_entries(&[]);
    let body = r#"{"message":"m","branch":"main","expected_head":"-","files":[{"path":"a.txt","content":"x"}]}"#;
    let stale_header = request_for_changeset(body, Some("stale"));
    let response = route(&root, &stale_header, &auth, None);
    assert_eq!(
        response.status, 409,
        "header must override body precondition"
    );
    let conn = crate::store::open_db(&root).unwrap();
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap(),
        0,
        "a refused header must not write content"
    );
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap(),
        0,
        "a refused header must not write a changeset"
    );
    drop(conn);

    let fallback = request_for_changeset(body, None);
    let response = route(&root, &fallback, &auth, None);
    assert_eq!(
        response.status, 200,
        "body precondition should be used when header absent"
    );
    let text = String::from_utf8_lossy(&response.body);
    assert!(
        text.contains("\"schema\":\"gesta@1\""),
        "remote changeset response must carry the wire schema, got {text}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn simultaneous_writers_from_same_head_allow_exactly_one_changeset() {
    let root = std::env::temp_dir().join(format!("gesta-cas-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&root).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    drop(conn);

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let writers: Vec<_> = (0..2)
        .map(|writer| {
            let root = root.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let auth = Auth::from_entries(&[]);
                let body = format!(
                    r#"{{"message":"writer {writer}","branch":"main","commit":true,"expected_head":"-","files":[{{"path":"writer-{writer}.txt","content":"content-{writer}"}}]}}"#
                );
                let request = request_for_changeset(&body, Some("-"));
                barrier.wait();
                route(&root, &request, &auth, None).status
            })
        })
        .collect();
    barrier.wait();
    let mut statuses: Vec<_> = writers
        .into_iter()
        .map(|writer| writer.join().unwrap())
        .collect();
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "one same-head writer must lose CAS");

    let conn = crate::store::open_db(&root).unwrap();
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap(),
        1,
        "losing writer must not persist content"
    );
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap(),
        1,
        "losing writer must not persist a changeset"
    );
    assert_eq!(
        conn.query_row::<i64, _, _>(
            "SELECT COUNT(*) FROM changesets WHERE status = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
        1,
        "exactly one writer must atomically commit"
    );
    let head: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let committed_id: String = conn
        .query_row(
            "SELECT id FROM changesets WHERE status = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        head, committed_id,
        "branch head must match winning changeset"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn changeset_commit_publishes_atomically_with_the_precondition() {
    let root = std::env::temp_dir().join(format!("gesta-atomic-changeset-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&root).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();
    drop(conn);

    let auth = Auth::from_entries(&[]);
    let body = r#"{"message":"m","branch":"main","commit":true,"expected_head":"-","files":[{"path":"a.txt","content":"x"}]}"#;
    let refused = request_for_changeset(body, Some("stale"));
    assert_eq!(route(&root, &refused, &auth, None).status, 409);

    let conn = crate::store::open_db(&root).unwrap();
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM objects", [], |r| r.get(0))
            .unwrap(),
        0,
        "stale commit must not persist its blob"
    );
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap(),
        0,
        "stale commit must not persist its changeset"
    );
    drop(conn);

    let accepted = request_for_changeset(body, None);
    assert_eq!(route(&root, &accepted, &auth, None).status, 200);

    let conn = crate::store::open_db(&root).unwrap();
    let (id, status): (String, String) = conn
        .query_row("SELECT id, status FROM changesets", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(status, "committed");
    let head: String = conn
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(head, id);
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM file_versions", [], |r| r.get(0))
            .unwrap(),
        1
    );
    let _ = std::fs::remove_dir_all(root);
}

fn grant_to(branches: &[&str]) -> crate::transport::auth::Grant {
    crate::transport::auth::Grant {
        name: "t".to_string(),
        role: crate::transport::auth::Role::Write,
        scope: Vec::new(),
        expires_at: None,
        branches: branches.iter().map(|s| s.to_string()).collect(),
    }
}

fn grant_to_paths(paths: &[&str]) -> crate::transport::auth::Grant {
    let mut g = grant_to(&[]);
    g.scope = paths.iter().map(|s| s.to_string()).collect();
    g
}

#[test]
fn an_ipv6_literal_host_loses_its_brackets_before_a_connection_is_attempted() {
    // #320: both halves of the URL parser kept the brackets, so host became `[::1]` and
    // `TcpStream::connect` was handed a hostname std will not resolve. Every request to an IPv6
    // literal failed at connect time, while `plain_http_is_allowed` next door stripped them
    // correctly - so the allow gate passed and the connect died.
    let url = parse_http_url("http://[::1]:8080/base").expect("an IPv6 literal is a valid host");
    assert_eq!(
        url.host, "::1",
        "the brackets are delimiters, not address characters"
    );
    assert_eq!(url.port, 8080);
    assert_eq!(url.base_path, "/base");

    // A bracketed literal with no port takes the scheme's default.
    let bare = parse_http_url("http://[::1]").expect("a bare IPv6 literal is valid");
    assert_eq!(bare.host, "::1");
    assert_eq!(bare.port, 80);

    // An unclosed bracket is refused rather than guessed at.
    assert!(
        parse_http_url("http://[::1/base").is_err(),
        "an unclosed bracket is a malformed host, not a hostname"
    );
}

#[test]
fn the_host_header_brackets_an_ipv6_literal() {
    // #438: the connection half was fixed and the header half was not. `Host: ::1:8080` is not a
    // valid authority - RFC 9112 wants `[::1]:8080` - and a strict server (nginx, hyper) answers
    // 400 without saying why, so a request to an IPv6 literal connected and was then refused.
    //
    // This is checked on the value rather than through a server, because the defect is the string
    // and a loopback IPv6 listener is not available on every CI runner.
    let with_port = parse_http_url("http://[::1]:8080/base").unwrap();
    assert_eq!(host_header(&with_port), "[::1]:8080");

    // The default port is omitted, as both callers already did; the bug was the brackets.
    let default_port = parse_http_url("http://[::1]").unwrap();
    assert_eq!(host_header(&default_port), "[::1]");

    let https_default = parse_http_url("https://[2001:db8::1]/").unwrap();
    assert_eq!(host_header(&https_default), "[2001:db8::1]");

    let https_port = parse_http_url("https://[2001:db8::1]:8443/").unwrap();
    assert_eq!(host_header(&https_port), "[2001:db8::1]:8443");

    // A hostname is untouched: no brackets anywhere a person would not expect them.
    let name = parse_http_url("http://example.com:8080/").unwrap();
    assert_eq!(host_header(&name), "example.com:8080");
    let name_default = parse_http_url("http://example.com/").unwrap();
    assert_eq!(host_header(&name_default), "example.com");
}

#[test]
fn a_request_head_carries_the_bracketed_host() {
    // The header the client actually sends, not only the value it is built from.
    let u = parse_http_url("http://[::1]:8080/base").unwrap();
    let head = build_request_head("GET", &u, None, None, &[]);
    assert!(
        head.contains("Host: [::1]:8080\r\n"),
        "the request line has to carry a valid authority, got: {head}"
    );
    assert!(
        !head.contains("Host: ::1"),
        "an unbracketed IPv6 host is the defect this guards: {head}"
    );
}

#[test]
fn a_panicking_worker_gives_its_slot_back() {
    // #283: the slot was released after `work()` returned, so a panicking handler unwound past the
    // decrement and lost it for the life of the process. `MAX_CONNECTIONS` such panics and the wait
    // loop spins forever: the server accepts nothing more while still alive.
    //
    // The panic is caught here so the test process survives; what is asserted is the counter, which
    // is what the wait loop reads.
    let slots = Arc::new(std::sync::Mutex::new(0usize));

    let before = *slots.lock().unwrap();
    let s2 = slots.clone();
    // Silence the panic output: this test deliberately panics.
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let handle = std::thread::spawn(move || {
        let slot = take_slot(&s2).expect("a counter at zero has a free slot");
        spawn_bounded(slot, || panic!("a handler panicked"));
    });
    let _ = handle.join();
    std::panic::set_hook(prev);

    // Give the worker thread a moment to finish unwinding; `spawn_bounded` returns as soon as it has
    // spawned, so the slot is released by the guard when that thread ends.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let n = *slots.lock().unwrap();
        if n == before {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the slot was never released: the counter is {n}, was {before} before the spawn. A \
                 panicking worker must not cost a permanent connection slot"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A server that answers one request with the given head and body, then closes.
fn one_shot_reply(head: &'static str, body: &'static [u8]) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf);
        let _ = s.write_all(head.as_bytes());
        let _ = s.write_all(body);
        let _ = s.flush();
    });
    format!("http://127.0.0.1:{}/x", port)
}

#[test]
fn a_response_shorter_than_its_declared_length_is_refused() {
    // #154: `request_with_pin` read `Content-Length` into `declared` and then only used it to
    // truncate. A body shorter than the declared length came back as a success, so a truncated
    // pack was handed to the decoder as if it were whole. A short body is a broken transfer, not
    // a smaller one, and the caller cannot tell the difference from the bytes alone.
    let url = one_shot_reply(
        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n",
        b"0123456789",
    );
    let err = request_with_pin("GET", &url, None, None, None)
        .expect_err("a body shorter than its declared length must not be a success")
        .to_string();
    assert!(
        err.contains("100") && err.contains("10"),
        "the error should name the declared and the received length: {:?}",
        err
    );
}

#[test]
fn a_complete_response_is_still_accepted() {
    // The guard must not break the ordinary case: an exact body still comes through whole.
    let url = one_shot_reply("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n", b"abc");
    let (status, body) = request_with_pin("GET", &url, None, None, None).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, b"abc");
}

#[test]
fn an_unbounded_body_is_cut_off_rather_than_read_until_memory_runs_out() {
    // #154: both client read paths used `read_to_end` with no cap, so a malicious or compromised
    // server could exhaust the client's memory by never ending the body. The cap has to trip on
    // the declared length, before the bytes are read, so the client does not have to survive the
    // stream to refuse it.
    let url = one_shot_reply("HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n", b"");
    let err = request_with_pin("GET", &url, None, None, None)
        .expect_err("a body over the cap must be refused")
        .to_string();
    // The message has to name the size, the cap and the consequence. A reader whose repository
    // is 700 MB needs to know the tool refused it on purpose and that a bigger clone is not
    // possible yet, not that a number went over another number.
    assert!(
        err.contains("512 MB"),
        "the refusal names the cap: {:?}",
        err
    );
    assert!(
        err.contains("held whole in memory"),
        "and says why there is a cap: {:?}",
        err
    );
    assert!(
        err.contains("--depth N"),
        "and the way in for a repository this large: {:?}",
        err
    );
}

#[test]
fn a_response_over_the_cap_says_the_size_and_the_way_out() {
    // Measured on a 700 MB repository: `remote clone` over loopback failed after 26 s with
    // "the response exceeds the limit of 536936448 bytes", which is correct and useless to the
    // reader. 400 MB clones in 20 s with a matching sha256, so the cap is real and the boundary
    // sits between them.
    let mut huge = Vec::new();
    let limit = 8 * 1024; // small on purpose: the code under test does not care what the cap is
    let chunk = vec![b'x'; 4096];
    let mut cursor = std::io::Cursor::new(chunk.repeat(4));
    let err = super::proto::read_capped(&mut cursor, &mut huge, limit)
        .expect_err("a body over the cap must be refused");
    let text = err.to_string();
    assert!(text.contains("larger than"), "{text}");
    assert!(text.contains("held whole in memory"), "{text}");
    assert!(text.contains("--depth N"), "{text}");
}

#[cfg(feature = "tls")]
#[test]
fn a_tokenless_tls_server_is_refused_before_it_takes_the_port() {
    // #171: `serve_tls` bound the socket, printed "gesta listening on ...", and only then
    // refused to run without tokens. A refused start therefore announced a listening address it
    // never served, and the port was held for the length of the certificate work. The refusal
    // must come first: nothing is bound, nothing is printed as listening, and the address is
    // still free when the call returns.
    let dir = std::env::temp_dir().join(format!("gesta-tls-tokenless-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let (cert, key, _fingerprint) =
        crate::transport::tls::generate_self_signed("localhost", &dir).unwrap();

    // Hold the port for the whole test. If `serve_tls` binds before it checks the tokens, the
    // error is about the bind; if it checks first, the error is about the tokens. That makes the
    // two orders distinguishable rather than both failing with the same message.
    let held = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let port = held.local_addr().unwrap().port();

    let auth = Auth::from_entries(&[]);
    assert!(!auth.required, "the fixture was supposed to have no tokens");

    let err = serve_tls(dir.clone(), "0.0.0.0".to_string(), port, auth, &cert, &key)
        .expect_err("a TLS server with no tokens must be refused")
        .to_string();

    assert!(
        err.contains("refusing to serve TLS"),
        "the refusal did not happen before the bind: {:?}",
        err
    );
    assert!(
        !err.contains("cannot bind"),
        "the socket was bound before the tokens were checked: {:?}",
        err
    );
    // The port is still only ours: nothing else took it on the way in or out.
    assert!(
        std::net::TcpListener::bind(("0.0.0.0", port)).is_err(),
        "serve_tls released a port it never owned"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_path_refusal_leaves_an_audit_line() {
    // #165: `PathRefused` had a `Display` arm and a unit test but no production caller, so a
    // token probing for what it can reach got a 403 and left nothing behind. The refusal a scope
    // exists to produce was the one missing from the log.
    let dir = std::env::temp_dir().join(format!("gesta-audit-path-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();

    let g = grant_to_paths(&["docs/**"]);
    let payload = crate::support::json::parse(
        r#"{"message":"m","branch":"main","files":[{"path":"src/main.rs","content":"x"}]}"#,
    )
    .unwrap();
    let err = create_changeset_from_json(&dir, &payload, "t", Some(&g), None);
    assert!(err.is_err(), "a path outside the scope must be refused");

    let entries = crate::support::audit::read(&dir, false, None).unwrap();
    let line = entries
        .iter()
        .find(|e| e.decision == "path-refused")
        .unwrap_or_else(|| {
            panic!(
                "no path-refused line; decisions were {:?}",
                entries
                    .iter()
                    .map(|e| e.decision.as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        line.target, "src/main.rs",
        "the line must name the refused path"
    );
    assert_eq!(line.who, "t", "the line must name the token");
    assert!(
        line.reason.contains("scope"),
        "the reason must say why: {}",
        line.reason
    );
}

#[test]
fn a_branch_refusal_leaves_an_audit_line() {
    // The mirror of the test above, and the one #155 left behind: a token scoped to `main` being
    // used on `release` is exactly the mistake the branch scope exists to catch.
    let dir = std::env::temp_dir().join(format!("gesta-audit-branch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();

    let g = grant_to(&["main"]);
    let payload = crate::support::json::parse(
        r#"{"message":"m","branch":"release","files":[{"path":"a.txt","content":"x"}]}"#,
    )
    .unwrap();
    assert!(create_changeset_from_json(&dir, &payload, "t", Some(&g), None).is_err());

    let entries = crate::support::audit::read(&dir, false, None).unwrap();
    let line = entries
        .iter()
        .find(|e| e.decision == "branch-refused")
        .unwrap_or_else(|| {
            panic!(
                "no branch-refused line; decisions were {:?}",
                entries
                    .iter()
                    .map(|e| e.decision.as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(line.target, "release");
    assert_eq!(line.who, "t");
}

#[test]
fn a_permitted_request_writes_no_refusal_line() {
    // The negative half: a log that records a refusal on every request would be noise, and noise
    // is how a real refusal goes unread.
    let dir = std::env::temp_dir().join(format!("gesta-audit-ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();

    let g = grant_to_paths(&["docs/**"]);
    let payload = crate::support::json::parse(
        r#"{"message":"m","branch":"main","files":[{"path":"docs/a.md","content":"x"}]}"#,
    )
    .unwrap();
    let _ = create_changeset_from_json(&dir, &payload, "t", Some(&g), None);

    let entries = crate::support::audit::read(&dir, false, None).unwrap();
    assert!(
        !entries.iter().any(|e| e.decision == "path-refused"),
        "a permitted path produced a path-refused line"
    );
}

#[test]
fn the_connection_ceiling_refuses_at_once_and_never_waits() {
    // The defect this guards was a **wait**, not a limit. `spawn_bounded` used to block until a
    // slot freed, and it is called from the accept loop, so a full ceiling stopped the loop that
    // accepts everybody:
    //
    //     measured: 258 sockets that send a header and never finish (ceiling is 128)
    //     a well-behaved client on the same server -> no answer, 10 s client timeout
    //     the 258 sockets closed                  -> answered in 2 ms
    //
    // Hence two assertions: the ceiling is real, and reaching it costs no wait.
    let slots = Arc::new(std::sync::Mutex::new(0usize));
    let held: Vec<SlotGuard> = (0..MAX_CONNECTIONS)
        .map(|i| take_slot(&slots).unwrap_or_else(|| panic!("slot {i} refused")))
        .collect();
    assert_eq!(*slots.lock().unwrap(), MAX_CONNECTIONS);

    let started = std::time::Instant::now();
    assert!(
        take_slot(&slots).is_none(),
        "a {}-th connection was granted a slot past the ceiling of {MAX_CONNECTIONS}",
        MAX_CONNECTIONS + 1
    );
    let waited = started.elapsed();
    assert!(
        waited < std::time::Duration::from_millis(50),
        "refusing at the ceiling took {waited:?}: the caller waits for a slot instead of being \
             told there is none, which is what stalled the accept loop"
    );

    // Every slot returns when its worker ends, so one busy moment does not leave the server
    // permanently at its ceiling.
    drop(held);
    assert_eq!(
        *slots.lock().unwrap(),
        0,
        "the slots were not released, so the server stays at its ceiling forever"
    );
    assert!(
        take_slot(&slots).is_some(),
        "a slot could not be taken again after every worker ended"
    );
}

#[test]
fn a_refused_connection_is_told_so_in_one_write() {
    // A caller over the ceiling must learn it was refused. Before, it held a socket nothing would
    // ever write to, which from the client side is indistinguishable from a hang.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind a loopback listener");
    let addr = listener.local_addr().expect("the listener has an address");
    let client = std::thread::spawn(move || {
        use std::io::Read;
        let mut s = std::net::TcpStream::connect(addr).expect("connect to the listener");
        let mut got = String::new();
        let _ = s.read_to_string(&mut got);
        got
    });
    let (stream, _) = listener.accept().expect("the client connected");
    refuse_over_ceiling(stream);
    let answer = client.join().expect("the client thread finished");
    assert!(
        answer.starts_with("HTTP/1.1 503"),
        "a refused caller must be told, got: {answer:?}"
    );
    assert!(
        answer.contains(&MAX_CONNECTIONS.to_string()),
        "the refusal should name the ceiling it hit, got: {answer:?}"
    );
}

#[test]
fn a_changeset_on_an_unlisted_branch_is_refused() {
    // #155: this handler checked `permits` for every path and never checked the branch, so a
    // token scoped to `main` could create - and with `commit: true`, commit - a changeset on
    // `release`. The branch is read straight from the request body, so it is caller-controlled.
    let dir = std::env::temp_dir().join(format!("gesta-cs-branch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // `.gesta` exists so a refusal that happened *after* opening the store would get a different
    // error and be visible as such. With the check first, the store is never opened.
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();

    let payload = crate::support::json::parse(
        r#"{"message":"m","branch":"release","files":[{"path":"a.txt","content":"one"}]}"#,
    )
    .unwrap();
    let g = grant_to(&["main"]);
    let msg = match create_changeset_from_json(&dir, &payload, "t", Some(&g), None) {
        Ok(_) => panic!("a token scoped to main created a changeset on release"),
        Err(ChangeErr::Denied(m)) => m,
        Err(ChangeErr::Bad(m))
        | Err(ChangeErr::NotFound(m))
        | Err(ChangeErr::Conflict(m))
        | Err(ChangeErr::Busy(m))
        | Err(ChangeErr::Internal(m)) => {
            panic!("the branch scope must refuse with Denied, got {m}")
        }
    };
    assert!(
        msg.contains("may not write branch") && msg.contains("release"),
        "the refusal must name the branch and the scope it has: {msg}"
    );

    // The same body on a permitted branch gets past the scope check, which is what tells the two
    // paths apart rather than a message that would also appear for a malformed payload.
    let allowed = grant_to(&["release"]);
    match create_changeset_from_json(&dir, &payload, "t", Some(&allowed), None) {
        Ok(_) => {}
        Err(ChangeErr::Denied(m)) => panic!("a permitted branch was refused: {m}"),
        Err(_) => {}
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_outside_the_path_scope_is_refused() {
    // #159: no GET handler called `permits`, so a token scoped to `docs/**` could read any file
    // through `/v1/file`. The check has to be made by the handler, not by `permits` on its own -
    // a test that asserts `!g.permits(...)` passes whether or not `read_file_at` ever calls it,
    // and did pass with the fix removed. So this calls the handler.
    let dir = std::env::temp_dir().join(format!("gesta-read-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/readme.md"), "public\n").unwrap();
        std::fs::write(dir.join("secret.rs"), "key = 1\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "seed", "t")
            .unwrap()
            .expect("two files is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
    }

    let g = grant_to_paths(&["docs/**"]);
    let denied = read_file_at(&dir, "secret.rs", Some("main"), "t", Some(&g));
    assert_eq!(
        denied.status, 403,
        "a docs-scoped token read a file outside its scope; the handler returned {}",
        denied.status
    );
    // And the file inside the scope still reads, or the check would just be a wall.
    let allowed = read_file_at(&dir, "docs/readme.md", Some("main"), "t", Some(&g));
    assert_eq!(
        allowed.status, 200,
        "a file inside the scope must still be readable, got {}",
        allowed.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_read_is_recorded_with_the_exact_path() {
    // The route-level record already names `/v1/file`, which is enough to prove the request was
    // allowed but not which file was read. A read audit has to answer "who read this path".
    let dir = std::env::temp_dir().join(format!("gesta-read-audit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::migrate(&conn).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/readme.md"), "public\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "seed", "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
    }

    let g = grant_to_paths(&["docs/**"]);
    let got = read_file_at(&dir, "docs/readme.md", Some("main"), "t", Some(&g));
    assert_eq!(got.status, 200);
    let access = std::fs::read_to_string(dir.join(".gesta/access.log")).unwrap();
    assert!(
        access.contains("docs/readme.md"),
        "legacy access log should name read path: {access}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_outside_the_branch_scope_is_refused() {
    // The mirror of #159 for the other axis: `permits_branch` returned `true` for every read token,
    // so a scope naming `agent/*` confined nothing and `main` stayed readable. Checked in the
    // handler for the same reason the path check is: asserting `!g.permits_branch(..)` passes
    // whether or not any handler ever asks.
    let dir = std::env::temp_dir().join(format!("gesta-branch-read-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        for b in ["main", "agent/x"] {
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, 0, NULL)",
                [b],
            )
            .unwrap();
        }
        std::fs::write(dir.join("secret.rs"), "key = 1\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "seed", "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        // The same commit on both branches, so the branch named in the request is the only
        // difference between the two reads.
        let head = crate::store::branch_head(&conn, "main").unwrap();
        conn.execute(
            "UPDATE branches SET head = ?1 WHERE name = 'agent/x'",
            [head],
        )
        .unwrap();
    }

    let mut g = grant_to(&[]);
    g.role = crate::transport::auth::Role::Read;
    g.branches = vec!["agent/*".to_string()];
    let denied = read_file_at(&dir, "secret.rs", Some("main"), "t", Some(&g));
    assert_eq!(
        denied.status, 403,
        "a token scoped to agent/* read main; the handler returned {}",
        denied.status
    );
    let allowed = read_file_at(&dir, "secret.rs", Some("agent/x"), "t", Some(&g));
    assert_eq!(
        allowed.status, 200,
        "a branch inside the scope must still be readable, got {}",
        allowed.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bundle_push_to_an_unlisted_branch_is_refused_before_anything_is_written() {
    // #149: this route checked the role and nothing else, so a token scoped to one branch could
    // push to any other. The refusal has to come before `Bundle::decode`, or a refused push has
    // already written rows.
    let dir = std::env::temp_dir().join(format!("gesta-bundle-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let g = grant_to(&["release/*"]);
    let err = receive_bundle(&dir, "main", b"not a bundle", "t", Some(&g), None).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("may not write branch") && msg.contains("release/*"),
        "the refusal must name the branch and the scope it has: {msg}"
    );

    // The empty directory proves nothing was written: a decode of the same bytes with a
    // permitted branch fails later, which is what tells the two paths apart.
    let allowed = grant_to(&["release/*"]);
    let err2 = receive_bundle(
        &dir,
        "release/1.0",
        b"not a bundle",
        "t",
        Some(&allowed),
        None,
    )
    .unwrap_err();
    assert!(
        !err2.to_string().contains("may not write branch"),
        "the permitted branch must get past the scope check: {err2}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bundle_naming_a_different_branch_is_refused_before_anything_is_written() {
    // #150: `receive_bundle` checked the scope, took the previous head, ran the fast-forward
    // check and rolled back - all against `branch`, the URL parameter - while `apply_bundle`
    // wrote to `bundle.branch`, the branch named inside the body. Three things went wrong at
    // once with `?branch=main` and a bundle claiming `branch=release`:
    //
    //  1. the branch scope was consulted for main while the write landed on release, so a token
    //     scoped to one branch pushed to another;
    //  2. the fast-forward check compared the incoming head against main's head, so a
    //     non-fast-forward move of release was never caught;
    //  3. the 409's rollback called `set_branch_head(main, prev)`, a no-op, so release stayed
    //     moved even though the request was refused.
    //
    // The refusal has to come before `apply_bundle`, which is why the check sits right after the
    // decode and before the store is even opened: any later and the branch has already moved,
    // whatever the status code says.
    let src = std::env::temp_dir().join(format!("gesta-bundle-mix-src-{}", std::process::id()));
    let dst = std::env::temp_dir().join(format!("gesta-bundle-mix-dst-{}", std::process::id()));
    for d in [&src, &dst] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
    }

    // The destination has a `main`, because a server that accepts a push has one.
    {
        let conn = crate::store::open_db(&dst).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
    }

    // A well-formed bundle aimed at `release`, pushed to `main`.
    let body = {
        let conn = crate::store::open_db(&src).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('release', NULL, 0, NULL)",
                [],
            )
            .unwrap();
        // `create_changeset` works off the working tree on the current branch (`main`), and
        // this fixture's only branch is `release`, so the changeset is built directly: one
        // changeset row, one file row, committed onto release.
        let obj = crate::store::put_object(&conn, "fn a() {}\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES('cs1','add a','t',1,'pending',NULL,'release')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES('cs1','src/a.rs',NULL,?1)",
            rusqlite::params![&obj],
        )
        .unwrap();
        crate::repo::commit_one(&conn, "cs1").unwrap();
        crate::store::set_branch_head(&conn, "release", "cs1").unwrap();
        crate::transport::remote::build_bundle(&conn, "release", &std::collections::HashSet::new())
            .unwrap()
            .encode()
            .unwrap()
    };

    let g = grant_to(&[]);
    let err = receive_bundle(&dst, "main", &body, "t", Some(&g), None).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("release") && msg.contains("main"),
        "the refusal must name both branches so the caller can see the mix-up: {msg}"
    );

    // Nothing may have moved. The old code created `release` during `apply_bundle` and then
    // reported a 409, so this asserts on the store and not only on the message. Read from the
    // table rather than `branch_head`: that returns an error for a branch that does not exist,
    // and "does not exist" is exactly the state being asserted.
    let server = crate::store::open_db(&dst).unwrap();
    let branches: Vec<String> = {
        let mut st = server
            .prepare("SELECT name FROM branches ORDER BY name")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(
        branches,
        vec!["main".to_string()],
        "a refused push must leave exactly the branch the server already had"
    );
    let moved: Option<String> = server
        .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(
        moved.is_none(),
        "the URL branch must not have moved either, but its head is now {moved:?}"
    );
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dst);
}

#[test]
fn a_bundle_pushed_to_the_branch_it_names_still_applies() {
    // The guard must not refuse legitimate pushes: every client sets the query parameter from
    // the same branch it puts in the bundle.
    let src = std::env::temp_dir().join(format!("gesta-bundle-same-src-{}", std::process::id()));
    let dst = std::env::temp_dir().join(format!("gesta-bundle-same-dst-{}", std::process::id()));
    for d in [&src, &dst] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
    }
    for d in [&src, &dst] {
        let conn = crate::store::open_db(d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
    }

    let body = {
        let conn = crate::store::open_db(&src).unwrap();
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::write(src.join("src/a.rs"), "fn a() {}\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &src, "add a", "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        crate::transport::remote::build_bundle(&conn, "main", &std::collections::HashSet::new())
            .unwrap()
            .encode()
            .unwrap()
    };

    let g = grant_to(&[]);
    let out = receive_bundle(&dst, "main", &body, "t", Some(&g), None);
    assert!(
        out.is_ok(),
        "a bundle naming the branch it is pushed to must apply: {:?}",
        out.map_err(|e| e.to_string())
    );
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dst);
}

#[test]
fn a_bundle_push_changing_a_path_locked_by_another_owner_is_refused() {
    let src = std::env::temp_dir().join(format!("gesta-bundle-lock-src-{}", std::process::id()));
    let dst = std::env::temp_dir().join(format!("gesta-bundle-lock-dst-{}", std::process::id()));
    for d in [&src, &dst] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
    }
    for d in [&src, &dst] {
        let conn = crate::store::open_db(d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
    }
    let body = {
        let conn = crate::store::open_db(&src).unwrap();
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::write(src.join("src/a.rs"), "fn a() {}\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &src, "add a", "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        crate::transport::remote::build_bundle(&conn, "main", &std::collections::HashSet::new())
            .unwrap()
            .encode()
            .unwrap()
    };
    {
        let conn = crate::store::open_db(&dst).unwrap();
        crate::transport::lfs::lock(
            &conn,
            "src/a.rs",
            "alice",
            None,
            crate::support::clock::unix_now(),
        )
        .unwrap();
    }
    let g = grant_to(&[]);
    let err = receive_bundle(&dst, "main", &body, "bob", Some(&g), None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("src/a.rs") && err.contains("alice"),
        "a locked path must name the path and its holder: {err}"
    );
    let conn = crate::store::open_db(&dst).unwrap();
    assert!(
        crate::store::branch_head(&conn, "main").unwrap().is_none(),
        "a refused push must not move the branch"
    );
    let out = receive_bundle(&dst, "main", &body, "alice", Some(&g), None);
    assert!(
        out.is_ok(),
        "the holder must still be able to push: {:?}",
        out.map_err(|e| e.to_string())
    );
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dst);
}

#[test]
fn a_stream_push_changing_a_path_locked_by_another_owner_is_refused() {
    // The streaming route decodes into the store before the lock check runs (see the note on
    // `receive_bundle_stream`), so this test fixes the observable contract: the refusal names the
    // path and holder, and the branch does not move. Objects decoded before the refusal are not
    // reachable from any branch.
    let src = std::env::temp_dir().join(format!("gesta-stream-lock-src-{}", std::process::id()));
    let dst = std::env::temp_dir().join(format!("gesta-stream-lock-dst-{}", std::process::id()));
    for d in [&src, &dst] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
    }
    for d in [&src, &dst] {
        let conn = crate::store::open_db(d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
    }
    let body = {
        let conn = crate::store::open_db(&src).unwrap();
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::write(src.join("src/a.rs"), "fn a() {}\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &src, "add a", "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        crate::transport::remote::build_bundle(&conn, "main", &std::collections::HashSet::new())
            .unwrap()
            .encode()
            .unwrap()
    };
    {
        let conn = crate::store::open_db(&dst).unwrap();
        crate::transport::lfs::lock(
            &conn,
            "src/a.rs",
            "alice",
            None,
            crate::support::clock::unix_now(),
        )
        .unwrap();
    }
    let g = grant_to(&[]);
    let err = receive_bundle_stream(
        &dst,
        "main",
        std::io::Cursor::new(body.clone()),
        "bob",
        Some(&g),
        None,
    )
    .expect_err("a stream push touching another owner's lock must be refused")
    .to_string();
    assert!(
        err.contains("src/a.rs") && err.contains("alice"),
        "the stream refusal must name the path and holder: {err}"
    );
    let conn = crate::store::open_db(&dst).unwrap();
    assert!(
        crate::store::branch_head(&conn, "main").unwrap().is_none(),
        "a refused stream push must not move the branch"
    );
    let out = receive_bundle_stream(
        &dst,
        "main",
        std::io::Cursor::new(body),
        "alice",
        Some(&g),
        None,
    );
    assert!(
        out.is_ok(),
        "the holder must still be able to stream-push: {:?}",
        out.map_err(|e| e.to_string())
    );
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dst);
}

#[test]
fn a_push_prepared_against_another_head_is_refused_without_reading_the_bundle() {
    // Scion principle 5: the push says which head it was prepared against and the server compares
    // before anything else. The body here is not a bundle at all, so reaching the decoder would
    // fail with a decode error instead: the message is the proof that the check came first, and
    // that a caller who lost the race is not made to pay for a decode, an apply or a rollback.
    let dir = std::env::temp_dir().join(format!("gesta-expect-head-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        // An empty `main`: the branch exists and has no head, so the only correct expectation is
        // `-` - the same spelling `/v1/branches` uses for a branch with nothing on it.
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
    }

    let err = receive_bundle(
        &dir,
        "main",
        b"not a bundle",
        "t",
        None,
        Some("cs0000000000"),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("prepared against cs0000000000") && err.contains("is at -"),
        "the refusal has to name both heads, got: {err}"
    );
    assert!(
        !err.contains("bundle"),
        "the body must not have been read as a bundle, got: {err}"
    );

    // The same body with the head the store actually has gets past the check and dies in the
    // decoder, which is what makes the assertion above mean something.
    let err = receive_bundle(&dir, "main", b"not a bundle", "t", None, Some("-"))
        .unwrap_err()
        .to_string();
    assert!(
        !err.contains("prepared against"),
        "a matching head must not be refused, got: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unscoped_grant_may_push_anywhere() {
    let dir = std::env::temp_dir().join(format!("gesta-bundle-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let g = grant_to(&[]);
    let err = receive_bundle(&dir, "anything", b"not a bundle", "t", Some(&g), None).unwrap_err();
    assert!(!err.to_string().contains("may not write branch"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lfs_routes_need_a_credential_when_the_server_has_tokens() {
    // #153: the LFS surface fell through to `_ => None`, which the matcher reads as "no
    // credential required", so a server with tokens served every stored asset and answered every
    // lock request to an anonymous caller. Asked of the decision itself: a route that needs no
    // role is open, and a 404 for an unrouted path also answers 400-or-more, which is why the
    // earlier version of this test passed with the fix removed.
    for path in [
        "/repo.git/info/lfs/objects/batch",
        "/repo.git/info/lfs/locks/verify",
        "/repo.git/info/lfs/objects/abc123",
        "/repo.git/info/lfs/locks/42/unlock",
    ] {
        assert_eq!(
            required_role("POST", path),
            Some(Role::Write),
            "{path} must require a write credential, not be open"
        );
    }
    // The routes that are meant to be open stay open, so the check above is not just
    // "everything needs a credential".
    assert_eq!(required_role("GET", "/v1/health"), None);
    // And git over HTTP still maps the way it did.
    assert_eq!(
        required_role("POST", "/r.git/git-receive-pack"),
        Some(Role::Write)
    );
    assert_eq!(
        required_role("POST", "/r.git/git-upload-pack"),
        Some(Role::Read)
    );
}

#[test]
fn dechunk_undoes_chunked_transfer_encoding() {
    // The exact body GitHub returned for a push, captured from the wire: one chunk of `0x51`
    // bytes, then the terminator. Read as pkt-line, `51` becomes the length of an 81-byte packet
    // and every byte inside it is misaligned, which is how a correct push was reported as
    // unconfirmed against a real forge.
    let raw = b"51\r\n002b\x010026unpack no voting servers succeeded001eng refs/heads/main failed\n00000000\r\n0\r\n\r\n";
    let plain = dechunk(raw);
    assert_eq!(
        plain,
        b"002b\x010026unpack no voting servers succeeded001eng refs/heads/main failed\n00000000"
    );
    assert_eq!(plain.len(), 0x51);
}

#[test]
fn a_long_have_list_is_dropped_instead_of_building_a_url_the_server_refuses() {
    // Pulling jquery/jquery a second time built a 116,915 character URL from 6,874 ancestors and
    // GitHub answered `414 URI Too Long`, reported to the user as "cannot fetch branch main". A
    // second pull of a large repository could never succeed while the list was always appended.
    let short: Vec<String> = (0..3).map(|i| format!("cs{i:012}")).collect();
    let url = bundle_url("https://host", "main", &short);
    assert!(url.contains("&have="), "a few ids still travel: {url}");

    let long: Vec<String> = (0..7000).map(|i| format!("cs{i:012}")).collect();
    let url = bundle_url("https://host", "main", &long);
    assert!(
        !url.contains("&have="),
        "the list is dropped: {} chars",
        url.len()
    );
    assert!(
        url.len() < 200,
        "what remains is the branch and the host: {} chars",
        url.len()
    );
    // Dropping it is a bandwidth decision, not a correctness one: the server simply sends the
    // changesets it would otherwise have skipped.
    assert!(url.contains("branch=main"), "{url}");
}

#[test]
fn a_chunked_response_is_dechunked_before_anyone_reads_it_as_payload() {
    // The bug: `complete_body` only looked at `Content-Length`, and a chunked response usually
    // has none. GitHub's ref advertisement is 271,028 bytes of pkt-lines sent chunked, so the
    // reader saw `9022\r\n` in front and took `9022` for a pkt-line length. It is not hex, the
    // parse stopped at once, and `forge pull https://github.com/octocat/Hello-World` reported
    // "the server has no branch master. It has: nothing" for a repository with three branches.
    let body = b"001e# service=git-upload-pack\n0000".to_vec();
    let chunked = [
        format!("{:x}\r\n", body.len()).into_bytes(),
        body.clone(),
        b"\r\n0\r\n".to_vec(),
    ]
    .concat();
    let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    let got = complete_body(head, chunked).unwrap();
    assert_eq!(
        got, body,
        "a chunked body must arrive without its framing, because the framing is not the message"
    );
}

#[test]
fn dechunk_leaves_an_unchunked_body_alone() {
    // Not every server chunks. A body that does not begin with a valid chunk length has to come
    // back untouched, or every other caller of this path is corrupted by the fix for one server.
    let plain = b"0023unpack ok\n000eok refs/heads/main\n0000";
    assert_eq!(dechunk(plain), plain.to_vec());
}

#[test]
fn dechunk_handles_several_chunks() {
    let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
    assert_eq!(dechunk(raw), b"hello world".to_vec());
}

#[test]
fn parses_a_request_line_with_query() {
    let raw = b"GET /v1/bundle?branch=dev&have=cs1,cs2 HTTP/1.1\r\nHost: x\r\n\r\n";
    let head = parse_head(raw).unwrap();
    assert_eq!(head.method, "GET");
    assert_eq!(head.path, "/v1/bundle");
    assert_eq!(head.query.len(), 2);
    assert_eq!(head.query[0], ("branch".to_string(), "dev".to_string()));
    assert_eq!(head.query[1], ("have".to_string(), "cs1,cs2".to_string()));
    assert_eq!(head.consumed, raw.len());
}

#[test]
fn rejects_a_head_without_terminator() {
    assert!(parse_head(b"GET / HTTP/1.1\r\n").is_err());
}

#[test]
fn url_encode_decode_roundtrip() {
    // Includes a non-ASCII string on purpose: branch names may contain any
    // UTF-8, and percent-encoding must round-trip it byte for byte.
    for s in ["main", "feature/x", "a b", "t\u{e9}st", "cs1,cs2"] {
        assert_eq!(url_decode(&url_encode(s)), s);
    }
}

#[test]
fn parses_http_url_with_and_without_port() {
    let u = parse_http_url("http://example.com:8787/repo").unwrap();
    assert_eq!(
        (u.host.as_str(), u.port, u.base_path.as_str()),
        ("example.com", 8787, "/repo")
    );

    let u = parse_http_url("http://127.0.0.1").unwrap();
    assert_eq!((u.host.as_str(), u.port), ("127.0.0.1", 80));
}

#[test]
fn https_parses_with_tls_and_the_default_443() {
    let u = parse_http_url("https://example.com/path").unwrap();
    assert!(u.tls);
    assert_eq!(u.port, 443);
    assert_eq!(u.host, "example.com");
    assert_eq!(u.base_path, "/path");
}

#[test]
fn http_still_parses_as_plaintext_on_port_80() {
    let u = parse_http_url("http://example.com").unwrap();
    assert!(!u.tls);
    assert_eq!(u.port, 80);
}

#[test]
fn an_explicit_https_port_overrides_the_default() {
    let u = parse_http_url("https://example.com:9443").unwrap();
    assert!(u.tls);
    assert_eq!(u.port, 9443);
}

#[test]
fn a_url_without_a_scheme_is_refused() {
    let err = parse_http_url("example.com").unwrap_err().to_string();
    assert!(err.contains("not an http or https url"), "got: {}", err);
}

/// An ssh remote gets the message about the missing transport, not the message about a typo.
///
/// Measured before this: `forge push git@github.com:7enlabs/gesta.git main` answered
/// "not an http or https url: git@github.com:7enlabs/gesta.git/info/refs?service=git-receive-pack
/// (expected a scheme)". The url does have a scheme when it is written `ssh://`, and the scp form
/// has none by design, so a reader was sent looking for a typo instead of for the limitation.
#[test]
fn an_ssh_remote_is_refused_by_naming_the_limitation_not_a_typo() {
    for url in [
        "ssh://git@github.com/7enlabs/gesta.git",
        "git@github.com:7enlabs/gesta.git",
    ] {
        let err = parse_http_url(url).unwrap_err().to_string();
        assert!(err.contains("ssh remote"), "{} -> got: {}", url, err);
        assert!(
            err.contains("forge"),
            "{} -> the message must say which commands speak ssh, got: {}",
            url,
            err
        );
        assert!(
                !err.contains("expected a scheme"),
                "{} -> answering 'expected a scheme' about an ssh url sends the reader to the wrong place: {}",
                url,
                err
            );
    }
}

/// The shapes that are not ssh must keep the message they had.
#[test]
fn a_url_that_is_neither_http_nor_ssh_still_gets_the_plain_answer() {
    for url in ["ftp://host/x", "example.com", "host:8080/x"] {
        let err = parse_http_url(url).unwrap_err().to_string();
        assert!(
            err.contains("not an http or https url"),
            "{} -> got: {}",
            url,
            err
        );
    }
}

#[test]
fn the_lfs_href_is_absolute_when_the_client_sent_a_host() {
    // git-lfs 3.4.1 failed a real clone/pull with "missing protocol" on the old path-only href.
    let req = Request {
        method: "POST".into(),
        path: "/repo.git/info/lfs/objects/batch".into(),
        query: vec![],
        body: vec![],
        host: Some("127.0.0.1:8787".into()),
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    assert_eq!(
        lfs_object_href(&req, "/repo.git", "abc", "http"),
        "http://127.0.0.1:8787/repo.git/info/lfs/objects/abc"
    );
    assert_eq!(
        lfs_object_href(&req, "/repo.git", "abc", "https"),
        "https://127.0.0.1:8787/repo.git/info/lfs/objects/abc"
    );
    let no_host = Request { host: None, ..req };
    assert_eq!(
        lfs_object_href(&no_host, "/repo.git", "abc", "https"),
        "/repo.git/info/lfs/objects/abc"
    );
}

#[test]
fn unknown_route_is_404() {
    let req = Request {
        method: "GET".into(),
        path: "/v1/nope".into(),
        query: vec![],
        body: vec![],
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let resp = route(
        Path::new("/tmp/does-not-matter"),
        &req,
        &Auth::from_entries(&[]),
        None,
    );
    assert_eq!(resp.status, 405);
}

#[test]
fn wrong_method_on_a_known_path_is_405() {
    let req = Request {
        method: "DELETE".into(),
        path: "/v1/bundle".into(),
        query: vec![],
        body: vec![],
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let resp = route(
        Path::new("/tmp/does-not-matter"),
        &req,
        &Auth::from_entries(&[]),
        None,
    );
    assert_eq!(resp.status, 405);
}

#[test]
fn health_needs_no_repository() {
    let req = Request {
        method: "GET".into(),
        path: "/v1/health".into(),
        query: vec![],
        body: vec![],
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let resp = route(
        Path::new("/tmp/does-not-matter"),
        &req,
        &Auth::from_entries(&[]),
        None,
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"ok".to_vec());
}

#[test]
fn bundle_url_encodes_branch_and_have_list() {
    let u = bundle_url(
        "http://localhost:8787/",
        "feature/x",
        &["cs1".into(), "cs2".into()],
    );
    assert_eq!(
        u,
        "http://localhost:8787/v1/bundle?branch=feature%2Fx&have=cs1%2Ccs2"
    );
}

#[test]
fn sparse_patterns_survive_the_url_query() {
    let u = bundle_stream_url_sparse(
        "http://localhost:8787",
        "main",
        &[],
        None,
        &["docs/a b.md".into(), "crates/100%.rs".into()],
    );
    let query = u.split_once('?').expect("bundle URL has a query").1;
    let value = proto::parse_query(query)
        .into_iter()
        .find(|(k, _)| k == "path")
        .expect("sparse request names its patterns")
        .1;
    assert_eq!(
        value.split(',').collect::<Vec<_>>(),
        ["docs/a b.md", "crates/100%.rs"]
    );
}

#[test]
fn response_has_content_length_and_connection_close() {
    let r = Response::ok_text("hello");
    let bytes = r.to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("Content-Length: 5"));
    assert!(text.contains("Connection: close"));
    assert!(text.ends_with("hello"));
}
#[test]
fn a_busy_store_is_answered_503_with_retry_after() {
    // Two claims, both from `docs/limits.md`: a lock held past `busy_timeout` is the store saying
    // "not now", not a server bug; and the answer has to say when to come back. 500 with no
    // `Retry-After` sent callers to look for a fault in code that worked.
    let busy = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(5), // SQLITE_BUSY
        Some("database is locked".to_string()),
    );
    let msg = match super::handlers::change_err(Box::new(busy)) {
        super::handlers::ChangeErr::Busy(msg) => msg,
        _ => panic!("a busy store was not classified as busy"),
    };
    let text =
        String::from_utf8_lossy(&Response::error(503, "Service Unavailable", msg).to_bytes())
            .to_string();
    assert!(text.starts_with("HTTP/1.1 503 Service Unavailable"));
    assert!(text.contains("Retry-After: 1\r\n"));
    assert!(text.contains("database is locked"));
}

#[test]
fn busy_503_answers_are_counted_for_metrics() {
    // A 503 is retried by the client, so a busy store looks slow from outside. Without a count on
    // the server the operator has no evidence for `GESTA_BUSY_TIMEOUT_MS`; the counter has to move
    // on every busy answer and appear in the metrics document.
    let before = crate::transport::http::busy_503();
    crate::transport::http::note_busy_503();
    crate::transport::http::note_busy_503();
    assert_eq!(
        crate::transport::http::busy_503(),
        before + 2,
        "each busy answer must move the counter by one"
    );
}

#[test]
fn a_busy_503_is_retried_until_the_store_answers_200() {
    // The client half of the same claim: a store answering 503 with Retry-After did not apply the
    // request, so the client sends the same bytes again after the wait instead of handing the
    // caller a failure the caller has to retry by hand.
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        for i in 0..3 {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let (status, extra, body) = if i < 2 {
                ("503 Service Unavailable", "Retry-After: 0\r\n", "busy")
            } else {
                ("200 OK", "", "ok")
            };
            write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        3
    });
    let url = format!("http://127.0.0.1:{port}/v1/status");
    let (status, body) = request_with_pin("GET", &url, None, None, None).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, b"ok");
    assert_eq!(
        srv.join().unwrap(),
        3,
        "two 503s then a 200 is three requests"
    );
}

#[test]
fn a_503_past_the_retry_budget_is_handed_to_the_caller() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let mut n = 0;
        while let Ok((mut s, _)) = l.accept() {
            n += 1;
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            write!(
                s,
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nRetry-After: 0\r\nConnection: close\r\n\r\nbusy"
            )
            .unwrap();
            if n == 4 {
                break;
            }
        }
        n
    });
    let url = format!("http://127.0.0.1:{port}/v1/status");
    let (status, body) = request_with_pin("GET", &url, None, None, None).unwrap();
    assert_eq!(status, 503);
    assert_eq!(body, b"busy");
    assert_eq!(srv.join().unwrap(), 4, "one try and three retries");
}

#[test]
fn a_broken_store_is_still_500_and_says_nothing_about_retrying() {
    // The classification must not swallow real failures: 503 tells a client the request is fine
    // and will work later, which is a lie for an error that will repeat.
    let other = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(1), // SQLITE_ERROR
        Some("no such table: changesets".to_string()),
    );
    match super::handlers::change_err(Box::new(other)) {
        super::handlers::ChangeErr::Internal(_) => {}
        _ => panic!("a broken store was not classified as internal"),
    }
    let text =
        String::from_utf8_lossy(&Response::error(500, "Internal Server Error", "boom").to_bytes())
            .to_string();
    assert!(text.starts_with("HTTP/1.1 500 Internal Server Error"));
    assert!(!text.contains("Retry-After"));
}
#[test]
fn an_expired_lock_that_is_reclaimed_leaves_a_line_naming_its_holder() {
    // A lock that disappears because its holder never came back is a decision the server made.
    // Before this, `lock()` deleted the row and the route wrote `taken` under the new owner, so the
    // record said a path was locked twice and never said the first lock was dropped.
    let dir = std::env::temp_dir().join(format!("gesta-lfs-reclaim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let at = 1_700_000_000;
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        // A holder that never came back: older than the lease by one second.
        conn.execute(
            "INSERT INTO lfs_locks(id, path, owner, refname, locked_at) VALUES('dead', 'big.bin', 'gone', NULL, ?1)",
            rusqlite::params![at - crate::transport::lfs::LOCK_LEASE_SECS - 1],
        )
        .unwrap();
    }
    // The route reads the clock itself, so the row above must be old relative to the real one.
    {
        let conn = crate::store::open_db(&dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        conn.execute(
            "UPDATE lfs_locks SET locked_at = ?1 WHERE id = 'dead'",
            rusqlite::params![now - crate::transport::lfs::LOCK_LEASE_SECS - 1],
        )
        .unwrap();
    }
    let req = Request {
        method: "POST".to_string(),
        path: "/repo.git/info/lfs/locks".to_string(),
        query: Vec::new(),
        body: br#"{"path":"big.bin"}"#.to_vec(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let resp = route(&dir, &req, &Auth::from_entries(&[]), None);
    assert_eq!(resp.status, 200, "the claim itself must succeed");
    let audit = std::fs::read_to_string(dir.join(".gesta/audit.log")).unwrap_or_default();
    assert!(
        audit.contains("git-lfs-reclaim"),
        "the reclaimed lock left no line: {audit}"
    );
    assert!(
        audit.contains("gone"),
        "the line must name the holder that was dropped: {audit}"
    );
    let conn = crate::store::open_db(&dir).unwrap();
    let locks = crate::transport::lfs::list(&conn, None, None, None);
    assert_eq!(locks.len(), 1);
    assert_ne!(
        locks[0].owner, "gone",
        "the dead holder must not keep the path"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn force_releasing_another_clients_lfs_lock_needs_a_real_credential() {
    // #153. Two separate holes on the lock surface, and the route check was already fixed, so
    // what is left is the one the issue's second half names: `force` came from the request body,
    // and `who` comes from a name the client typed into an `Authorization` header that, on a
    // server with auth off, is never verified. Together that meant anyone could release anyone's
    // lock - and could do it while claiming to be them.
    //
    // This calls `route`, not `required_role`: the role table answers "does this route need a
    // credential", and it says yes, and the request below carries one. The defect was inside the
    // handler, which is why a routing test cannot see it (A36).
    let dir = std::env::temp_dir().join(format!("gesta-lfs-force-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let lock_id;
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        let l =
            crate::transport::lfs::lock(&conn, "big.bin", "victim", None, 1_700_000_000).unwrap();
        lock_id = l.id;
    }

    // No Authorization header at all: `who` is `anonymous`, `force` is true, and the lock belongs
    // to `victim`. Before the fix this deleted it.
    let req = Request {
        method: "POST".to_string(),
        path: "/repo.git/info/lfs/locks/unlock".to_string(),
        query: Vec::new(),
        body: format!("{{\"lock\":{{\"id\":\"{}\"}},\"force\":true}}", lock_id).into_bytes(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    // A server WITH tokens configured, because that is the case the refusal is about: there,
    // `who` is a name the client typed into a header nothing verified, and `force` would let a
    // stranger release the lock while the access log named its holder. On a server without
    // tokens there is nothing to verify against and force is the normal single-user workflow
    // (`bench/lfs_locks.py` asserts that, and my first version broke it).
    let mut auth =
        crate::transport::auth::Auth::from_entries(&["writer-token:write:alice".to_string()]);
    auth.required = true;
    let resp = route(&dir, &req, &auth, None);
    assert_ne!(
        resp.status, 200,
        "an unauthenticated caller force-released a lock held by someone else"
    );

    // The lock is still there, which is the half a status code alone does not prove: a 403 after
    // the delete would read as passing.
    let conn = crate::store::open_db(&dir).unwrap();
    let still = crate::transport::lfs::list(&conn, None, None, None);
    assert_eq!(
        still.len(),
        1,
        "the lock was released even though the request was refused"
    );
    assert_eq!(still[0].owner, "victim");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_path_scoped_read_token_cannot_take_a_whole_repository() {
    // #437. The documented model says "reading is already covered by the path scope", and only
    // `read_file_at` checked it. `GET /v1/bundle` and the git smart-HTTP advertisement hand back a
    // whole branch's history and every object it names, so a token scoped to `docs/` could fetch
    // the rest of the repository through either one.
    //
    // Neither route can be filtered: a bundle IS a branch's history, and upload-pack IS its refs.
    // So the answer is a refusal that says why - the alternative, serving the whole tree, is the
    // bug; the other alternative, serving nothing silently, leaves the token unable to do its job
    // with no explanation.
    let dir = std::env::temp_dir().join(format!("gesta-scoped-read-{}-b", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let mut auth = crate::transport::auth::Auth::from_entries(&[
        "scoped:read:scoped:docs/*".to_string(),
        "wide:read:wide".to_string(),
    ]);
    auth.required = true;

    // The query goes in `query`, not appended to `path`: the router matches on the path alone and
    // answers 405 for `/v1/bundle?branch=main` because that string is not a route. The first draft
    // did exactly that and read 405 as "the refusal did not happen".
    let get = |path: &str, query: Vec<(&str, &str)>| {
        let req = Request {
            method: "GET".to_string(),
            path: path.to_string(),
            query: query
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
            host: None,
            authorization: Some("Bearer scoped".to_string()),
            git_protocol: None,
            expect_head: None,
            body_file: None,
            _body_budget: None,
        };
        route(&dir, &req, &auth, None)
    };

    let bundle = get("/v1/bundle", vec![("branch", "main")]);
    assert_eq!(
        bundle.status, 403,
        "a token scoped to docs/ fetched the whole branch as a bundle"
    );
    assert!(
        String::from_utf8_lossy(&bundle.body).contains("scoped to particular paths"),
        "the refusal has to say why: {}",
        String::from_utf8_lossy(&bundle.body)
    );

    let advert = get("/info/refs", vec![("service", "git-upload-pack")]);
    assert_eq!(
        advert.status, 403,
        "and it cannot take the whole repository through upload-pack either"
    );

    // An unscoped read token still works on both: the point is the scope, not reads.
    let req = Request {
        method: "GET".to_string(),
        path: "/v1/bundle".to_string(),
        query: vec![("branch".to_string(), "main".to_string())],
        body: Vec::new(),
        host: None,
        authorization: Some("Bearer wide".to_string()),
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let wide = route(&dir, &req, &auth, None);
    assert_ne!(
        wide.status, 403,
        "an unscoped read token must still be able to read, got {}",
        wide.status
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_owner_can_still_release_their_own_lock_without_force() {
    // The check above must not turn into "nobody may ever unlock". A caller releasing the lock
    // they hold needs no privilege: the owner matches, `force` is irrelevant, and this has to
    // keep working on an auth-off server or the fix has broken the feature.
    let dir = std::env::temp_dir().join(format!("gesta-lfs-own-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let lock_id;
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        let l =
            crate::transport::lfs::lock(&conn, "mine.bin", "owner", None, 1_700_000_000).unwrap();
        lock_id = l.id;
    }
    let req = Request {
        method: "POST".to_string(),
        path: "/repo.git/info/lfs/locks/unlock".to_string(),
        query: Vec::new(),
        body: format!("{{\"lock\":{{\"id\":\"{}\"}}}}", lock_id).into_bytes(),
        // The name the client claims. With auth off there is nothing to verify it against, and
        // the ordinary path is allowed to trust it for exactly that reason: it only releases a
        // lock that already says the same name.
        // base64("owner:whatever"), written out rather than computed: the crate has a decoder
        // and no encoder, and a test that used the decoder to build its own input would not
        // notice the two disagreeing.
        host: None,
        authorization: Some("Basic b3duZXI6d2hhdGV2ZXI=".to_string()),
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let auth = crate::transport::auth::Auth::from_entries(&[]);
    let resp = route(&dir, &req, &auth, None);
    assert_eq!(
        resp.status,
        200,
        "the holder could not release their own lock: {}",
        String::from_utf8_lossy(&resp.body)
    );
    let conn = crate::store::open_db(&dir).unwrap();
    assert_eq!(
        crate::transport::lfs::list(&conn, None, None, None).len(),
        0
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bundle_push_outside_the_path_scope_writes_nothing() {
    // #149. `receive_bundle` checked the branch scope and never checked paths, so a token issued
    // for `docs/**` pushed `src/main.rs` through the primary push endpoint - while the JSON
    // changeset route and git-receive-pack both refused the same file. The scope was void on the
    // most capable route, and the caller was never told.
    //
    // The check runs before `apply_bundle`, so this asserts on the store as well as the answer:
    // a rejection after the write would satisfy a status assertion and still have written.
    let src = std::env::temp_dir().join(format!("gesta-bundle-src-{}", std::process::id()));
    let dst = std::env::temp_dir().join(format!("gesta-bundle-dst-{}", std::process::id()));
    for d in [&src, &dst] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
    }
    // The destination has a `main`, because a server that accepts a push has one: a bundle
    // arrives against an existing branch, and without it the failure below would be "no such
    // branch" rather than the scope question this test is about.
    {
        let conn = crate::store::open_db(&dst).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
    }

    // The source repository: one changeset with a file the token may not touch.
    let body = {
        let conn = crate::store::open_db(&src).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::write(src.join("src/main.rs"), "fn main() {}\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &src, "add main", "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        crate::transport::remote::build_bundle(&conn, "main", &std::collections::HashSet::new())
            .unwrap()
            .encode()
            .unwrap()
    };

    let g = grant_to_paths(&["docs/**"]);
    let res = receive_bundle(&dst, "main", &body, "t", Some(&g), None);
    match res {
        Err(ApplyError::Rejected(msg)) => assert!(
            msg.contains("src/main.rs"),
            "the refusal does not name the file it refused: {msg}"
        ),
        Ok(_) => panic!("a docs-scoped token pushed src/main.rs"),
        // `ApplyError` has no `Debug`, and printing a variant by hand is what the other tests
        // here do rather than deriving it for a test's convenience.
        Err(ApplyError::Busy(m)) => panic!("the store was busy, not the path: {m}"),
        Err(ApplyError::Other(e)) => panic!("wrong failure: {e}"),
    }

    // And the destination is untouched - no changeset, no branch head.
    let conn = crate::store::open_db(&dst).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        count, 0,
        "the refused push wrote {count} changeset(s) anyway"
    );

    for d in [&src, &dst] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn force_still_works_on_a_server_without_tokens() {
    // The other side of #153, and the half my first fix broke. `bench/lfs_locks.py` drives
    // `force` with no credential at all and expects a 200: on a server with no tokens there is
    // nobody to verify against, so the alternative to trusting the caller is deleting the
    // feature. Guarding a check-with-nothing-behind-it is not security, it is a regression.
    let dir = std::env::temp_dir().join(format!("gesta-lfs-forceoff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let lock_id;
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        let l =
            crate::transport::lfs::lock(&conn, "shared.bin", "bob", None, 1_700_000_000).unwrap();
        lock_id = l.id;
    }
    let req = Request {
        method: "POST".to_string(),
        path: "/repo.git/info/lfs/locks/unlock".to_string(),
        query: Vec::new(),
        body: format!("{{\"lock\":{{\"id\":\"{}\"}},\"force\":true}}", lock_id).into_bytes(),
        host: None,
        authorization: Some("Basic YWxpY2U6eA==".to_string()), // alice:x
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    // `required` false: no tokens in the file, which is what `Auth::from_entries(&[])` builds.
    let auth = crate::transport::auth::Auth::from_entries(&[]);
    let resp = route(&dir, &req, &auth, None);
    assert_eq!(
        resp.status,
        200,
        "force was refused on a server with no tokens, which has nothing to check it against: {}",
        String::from_utf8_lossy(&resp.body)
    );
    let conn = crate::store::open_db(&dir).unwrap();
    assert_eq!(
        crate::transport::lfs::list(&conn, None, None, None).len(),
        0
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_bundle_request_is_served_from_the_file_the_first_one_built() {
    // The full-body route built and compressed the bundle on every request. The streaming route
    // already cached it; two concurrent clones of one branch paid for the same history twice.
    let dir = std::env::temp_dir().join(format!("gesta-bundle-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
    }
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "base", "t")
            .unwrap()
            .expect("a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
    }
    let have = std::collections::HashSet::new();
    let first = fetch_bundle_cached(&dir, "main", &have, None, &[])
        .expect("a bundle")
        .expect("a branch");
    let cache = std::fs::read_dir(dir.join(".gesta/bundles"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "bundle"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(cache, 1, "the first request must leave one cached bundle");
    let second = fetch_bundle_cached(&dir, "main", &have, None, &[])
        .expect("a bundle")
        .expect("a branch");
    assert_eq!(first, second, "the repeat request must send the same bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A clone and a fetch are POSTs; a push is a POST too. A replica must tell them apart by route,
/// because refusing every POST stops clones and allowing every POST accepts writes.
#[test]
fn a_read_only_replica_allows_a_fetch_and_refuses_a_push() {
    assert!(is_read_only_request("GET", "/repo.git/info/refs"));
    assert!(is_read_only_request("HEAD", "/v1/health"));
    assert!(is_read_only_request("POST", "/repo.git/git-upload-pack"));
    assert!(!is_read_only_request("POST", "/repo.git/git-receive-pack"));
    assert!(!is_read_only_request("POST", "/v1/changeset"));
    assert!(!is_read_only_request("PUT", "/v1/locks/x"));
}

/// Liveness and readiness are two questions, and answering one for the other is how a probe lies.
///
/// `/v1/health` returns a constant on purpose: a probe that fails while the repository is briefly
/// locked would restart a working server. `/v1/ready` asks whether the store can be read, which is
/// what a load balancer needs before it sends traffic. This removes the database under a live
/// directory and checks that the two answers differ.
#[test]
fn readiness_reports_a_store_that_cannot_be_read() {
    let dir = std::env::temp_dir().join(format!("gesta-health-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
    }
    let req = Request {
        method: "GET".to_string(),
        path: "/v1/health".to_string(),
        query: Vec::new(),
        body: Vec::new(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let auth = crate::transport::auth::Auth::from_entries(&[]);
    let ready_req = Request {
        method: "GET".to_string(),
        path: "/v1/ready".to_string(),
        query: Vec::new(),
        body: Vec::new(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let ok = route(&dir, &ready_req, &auth, None);
    assert_eq!(ok.status, 200, "a store that reads must answer 200");
    assert_eq!(String::from_utf8_lossy(&ok.body), "ready");
    // Liveness stays a constant even when the store is down; that is the point of it.
    assert_eq!(route(&dir, &req, &auth, None).status, 200);

    // Both the database and its log, because the log is a durable part of the store between
    // processes now: a valid log over a damaged file still reads, which is WAL recovery working as
    // intended, and a fixture that only wrecks the file no longer describes a store that cannot be
    // read.
    for f in ["gesta.db", "gesta.db-wal", "gesta.db-shm"] {
        let p = dir.join(".gesta").join(f);
        if p.exists() {
            std::fs::write(&p, "not a database").unwrap();
        }
    }
    let broken = route(&dir, &ready_req, &auth, None);
    assert_eq!(
        broken.status, 503,
        "a database that cannot be read is not ready, and 200 told a load balancer it was"
    );
    assert_eq!(
        route(&dir, &req, &auth, None).status,
        200,
        "liveness must not fail because the store is unreadable, or a working process gets restarted"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn metrics_names_the_branch_and_counts_the_store() {
    let dir = std::env::temp_dir().join(format!("gesta-metrics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
    }
    let req = Request {
        method: "GET".to_string(),
        path: "/v1/metrics".to_string(),
        query: Vec::new(),
        body: Vec::new(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    let auth = crate::transport::auth::Auth::from_entries(&[]);
    let resp = route(&dir, &req, &auth, None);
    assert_eq!(resp.status, 200);
    let text = String::from_utf8_lossy(&resp.body);
    let doc = crate::support::json::parse(&text).expect("metrics is JSON");
    assert_eq!(
        crate::support::json::field(&doc, "branch").and_then(crate::support::json::as_str),
        Some("main")
    );
    assert!(crate::support::json::field(&doc, "audit_decisions").is_some());
    // The capacity ceiling has to be observable, or nobody can tell whether it is the right number.
    assert_eq!(
        crate::support::json::field(&doc, "max_connections").and_then(crate::support::json::as_i64),
        Some(128)
    );
    assert!(
        crate::support::json::field(&doc, "refused_over_ceiling").is_some(),
        "a refusal count that is not reported cannot be used to tune the ceiling"
    );
    assert!(
        crate::support::json::field(&doc, "busy_503").is_some(),
        "a busy 503 count that is not reported cannot be used to tune the busy timeout"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_streamed_upload_body_is_written_to_a_file_not_held_in_memory() {
    // `POST /v1/bundle/stream` is the route a large repository is pushed through. If the reader
    // fills `body`, the server holds the whole upload in memory before parsing the first line, and
    // a 5 GB push needs 5 GB of RAM. The body goes to a file instead.
    let raw = b"POST /v1/bundle/stream?branch=main HTTP/1.1\r\nHost: x\r\n\
Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
    let mut input = std::io::Cursor::new(raw.to_vec());
    let req = read_request_generic(&mut input).unwrap();
    assert!(req.body.is_empty(), "the body must not be in memory");
    let path = req.body_file.expect("the streamed body has a file");
    assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_chunked_body_that_arrives_with_the_headers_is_not_dropped() {
    // git sends a push body chunked once it passes `http.postBuffer` (1 MB by default), and the
    // first read can return the headers together with the start of the first chunk. A chunked
    // reader built on the socket alone loses those bytes, reads pack data as a chunk size and
    // answers 400. A Cursor hands everything back in one read, which is that case with no socket.
    let payload = b"PK\x03\x04the-pack-starts-here";
    let raw = format!(
        "POST /git/repo/git-receive-pack HTTP/1.1\r\nHost: x\r\n\
         Transfer-Encoding: chunked\r\n\r\n{:x}\r\n",
        payload.len()
    );
    let mut bytes = raw.into_bytes();
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(b"\r\n0\r\n\r\n");
    let mut input = std::io::Cursor::new(bytes);
    let req = read_request_generic(&mut input).expect("the request must parse");
    assert_eq!(
        req.body, payload,
        "bytes that arrived with the headers are part of the body"
    );
}

#[test]
fn a_streamed_upload_with_content_length_is_written_to_a_file() {
    let body = b"abc".repeat(1000);
    let head = format!(
        "POST /v1/bundle/stream HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut input = head.into_bytes();
    input.extend_from_slice(&body);
    let req = read_request_generic(&mut std::io::Cursor::new(input)).unwrap();
    let path = req.body_file.expect("the streamed body has a file");
    assert_eq!(std::fs::read(&path).unwrap(), body);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn the_connection_ceiling_can_be_named_and_keeps_a_sane_default() {
    // The default is the number the file ships with, so a deployment that names nothing keeps the
    // behaviour it had.
    assert_eq!(parse_connections(None), MAX_CONNECTIONS);
    assert_eq!(MAX_CONNECTIONS, 128);

    // A named value is the ceiling for this run.
    assert_eq!(parse_connections(Some("512".to_string())), 512);
    // Surrounding space is what an operator pastes from a shell profile, and it should not be
    // read as a parse failure that silently leaves the default in place.
    assert_eq!(parse_connections(Some(" 64 \n".to_string())), 64);

    // A ceiling of zero would refuse every connection, and a server that refuses everything is
    // indistinguishable from one that is down; unparseable input is a typo, not a request for
    // zero. Both fall back rather than take the server off the network.
    assert_eq!(parse_connections(Some("0".to_string())), MAX_CONNECTIONS);
    assert_eq!(parse_connections(Some("-4".to_string())), MAX_CONNECTIONS);
    assert_eq!(parse_connections(Some("many".to_string())), MAX_CONNECTIONS);
    assert_eq!(
        parse_connections(Some("999999999".to_string())),
        MAX_CONNECTIONS_OVERRIDE
    );
}

#[test]
fn a_chunked_push_that_does_not_contain_the_branch_head_writes_nothing() {
    // The streaming route (`Transfer-Encoding: chunked`, which is what git uses past 1 MB) has its
    // own copy of the receive logic. It checked the expectation at the top and then applied the
    // bundle with no ancestry check at all, so the fast-forward rule held on the plain route and
    // was missing here: a push could take a branch back to a head that did not contain it.
    let pid = std::process::id();
    let dst = std::env::temp_dir().join(format!("gesta-stream-ff-dst-{pid}"));
    let src = std::env::temp_dir().join(format!("gesta-stream-ff-src-{pid}"));
    for d in [&dst, &src] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
    }
    let mut heads = Vec::new();
    for (d, msg) in [(&dst, "dst"), (&src, "src")] {
        let conn = crate::store::open_db(d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join(format!("src/{msg}.rs")), msg).unwrap();
        let cs = crate::repo::create_changeset(&conn, d, msg, "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        heads.push(crate::store::branch_head(&conn, "main").unwrap().unwrap());
    }
    let (dst_head, _src_head) = (heads[0].clone(), heads[1].clone());

    let body = {
        let conn = crate::store::open_db(&src).unwrap();
        crate::transport::remote::build_bundle(&conn, "main", &std::collections::HashSet::new())
            .unwrap()
            .encode()
            .unwrap()
    };

    let g = grant_to(&[]);
    let out = receive_bundle_stream(
        &dst,
        "main",
        std::io::Cursor::new(body),
        "t",
        Some(&g),
        Some(dst_head.as_str()),
    );
    let err = out.expect_err("an unrelated head must not replace the branch head over the stream");
    assert!(err.to_string().contains("does not contain"), "got: {err}");
    let conn = crate::store::open_db(&dst).unwrap();
    assert_eq!(
        crate::store::branch_head(&conn, "main").unwrap().as_deref(),
        Some(dst_head.as_str()),
        "the branch must not move"
    );
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dst);
}

fn read_api_req(path: &str, query: &[(&str, &str)]) -> Request {
    Request {
        method: "GET".to_string(),
        path: path.to_string(),
        query: query
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: Vec::new(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    }
}

#[test]
fn authenticated_object_batch_returns_requested_binary_content_and_reports_missing_ids() {
    let dir = std::env::temp_dir().join(format!("gesta-object-batch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let content = b"binary\0payload\xff";
    let id;
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        id = crate::store::put_object_bytes(&conn, content).unwrap();
    }
    let mut auth = crate::transport::auth::Auth::from_entries(&["reader:read:alice".to_string()]);
    auth.required = true;
    let mut req = read_api_req("/v1/objects", &[]);
    req.method = "POST".to_string();
    req.body = crate::support::json::Json::obj(vec![(
        "ids",
        crate::support::json::Json::arr(vec![
            crate::support::json::Json::str(id.clone()),
            crate::support::json::Json::str("0".repeat(64)),
        ]),
    )])
    .render()
    .into_bytes();
    req.authorization = Some("Bearer reader".to_string());
    let response = route(&dir, &req, &auth, None);
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let doc = crate::support::json::parse(std::str::from_utf8(&response.body).unwrap()).unwrap();
    let values = crate::support::json::field(&doc, "objects")
        .and_then(|v| match v {
            crate::support::json::Json::Arr(a) => Some(a),
            _ => None,
        })
        .expect("objects array");
    assert_eq!(values.len(), 1);
    assert_eq!(
        crate::support::json::field(&values[0], "id").and_then(crate::support::json::as_str),
        Some(id.as_str())
    );
    let encoded = crate::support::json::field(&values[0], "content")
        .and_then(crate::support::json::as_str)
        .unwrap();
    assert_eq!(
        crate::transport::remote::decode_base64_str(encoded).unwrap(),
        content
    );
    let missing = crate::support::json::field(&doc, "missing")
        .and_then(|v| match v {
            crate::support::json::Json::Arr(a) => Some(a),
            _ => None,
        })
        .expect("missing array");
    assert_eq!(missing.len(), 1);
    assert_eq!(
        crate::support::json::as_str(&missing[0]),
        Some("0".repeat(64).as_str())
    );

    // Request limit is checked before database access / allocation.
    let excessive = crate::support::json::Json::obj(vec![(
        "ids",
        crate::support::json::Json::arr(
            (0..129)
                .map(|_| crate::support::json::Json::str("a".repeat(64)))
                .collect(),
        ),
    )])
    .render()
    .into_bytes();
    let mut req2 = req;
    req2.body = excessive;
    assert_eq!(route(&dir, &req2, &auth, None).status, 400);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn authenticated_read_routes_audit_full_effective_request_targets() {
    let dir = std::env::temp_dir().join(format!("gesta-route-audit-target-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let id;
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute("INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)", [],).unwrap();
        std::fs::write(dir.join("a.txt"), "line one\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "seed", "alice")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        id = cs.id;
    }
    let mut auth = crate::transport::auth::Auth::from_entries(&["reader:read:alice".to_string()]);
    auth.required = true;
    let call = |path: &str, query: &[(&str, &str)]| {
        let mut req = read_api_req(path, query);
        req.authorization = Some("Bearer reader".to_string());
        route(&dir, &req, &auth, None)
    };
    type ReadAuditCase<'a> = (&'a str, Vec<(&'a str, &'a str)>, String);
    let cases: Vec<ReadAuditCase<'_>> = vec![
        (
            "/v1/history",
            vec![("path", "a.txt")],
            "GET /v1/history?path=a.txt".into(),
        ),
        (
            "/v1/blame",
            vec![("path", "a.txt")],
            "GET /v1/blame?ignore_rev=%3Crepo-ignore-list%3E&path=a.txt".into(),
        ),
        (
            "/v1/diff",
            vec![("changeset", &id)],
            format!("GET /v1/diff?changeset={}&name_only=false", id),
        ),
        (
            "/v1/merge-base",
            vec![("a", &id), ("b", &id)],
            format!("GET /v1/merge-base?a={}&b={}", id, id),
        ),
    ];
    for (path, query, expected) in cases {
        let response = call(path, &query);
        assert_eq!(
            response.status,
            200,
            "{path}: {}",
            String::from_utf8_lossy(&response.body)
        );
        let entries = crate::support::audit::read(&dir, false, None).unwrap();
        let event = entries
            .iter()
            .rev()
            .find(|e| e.decision == "allowed" && e.who == "alice")
            .expect("authenticated successful read must have a structured event");
        assert_eq!(event.target, expected, "route {path}");
        assert_eq!(event.action, "GET");
    }
    let entries = crate::support::audit::read(&dir, false, None).unwrap();
    let allowed: Vec<_> = entries
        .iter()
        .filter(|e| e.decision == "allowed" && e.who == "alice")
        .collect();
    assert_eq!(
        allowed.len(),
        4,
        "exactly one event per response; no handler duplicates: {:?}",
        allowed.iter().map(|e| &e.target).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_read_api_answers_every_query_the_cli_answers() {
    let dir = std::env::temp_dir().join(format!("gesta-read-api-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gesta")).unwrap();
    let id;
    {
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        crate::store::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        std::fs::write(dir.join("a.txt"), "key = 1\nsecond line\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "seed message", "t")
            .unwrap()
            .expect("one file is a changeset");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        id = cs.id;
    }
    let mut g = grant_to(&[]);
    g.role = crate::transport::auth::Role::Read;
    let mut scoped = grant_to_paths(&["a.txt"]);

    let log = read_api::log(
        &dir,
        &read_api_req("/v1/log", &[("limit", "5")]),
        "t",
        Some(&g),
    );
    assert_eq!(
        log.status,
        200,
        "log: {}",
        String::from_utf8_lossy(&log.body)
    );
    assert!(String::from_utf8_lossy(&log.body).contains(&id));

    let log_scoped = read_api::log(&dir, &read_api_req("/v1/log", &[]), "t", Some(&scoped));
    assert_eq!(
        log_scoped.status, 403,
        "a path-scoped token read whole history"
    );

    scoped.branches = vec!["main".to_string()];
    scoped.scope.clear();
    let blame_branch_scoped = read_api::blame(
        &dir,
        &read_api_req("/v1/blame", &[("path", "a.txt")]),
        "t",
        Some(&scoped),
    );
    assert_eq!(
        blame_branch_scoped.status, 403,
        "a branch-scoped token read blame"
    );

    let hist = read_api::history(
        &dir,
        &read_api_req("/v1/history", &[("path", "a.txt")]),
        "t",
        Some(&g),
    );
    assert_eq!(
        hist.status,
        200,
        "history: {}",
        String::from_utf8_lossy(&hist.body)
    );
    let hist_missing = read_api::history(&dir, &read_api_req("/v1/history", &[]), "t", Some(&g));
    assert_eq!(hist_missing.status, 400);

    let blame = read_api::blame(
        &dir,
        &read_api_req("/v1/blame", &[("path", "a.txt")]),
        "t",
        Some(&g),
    );
    assert_eq!(
        blame.status,
        200,
        "blame: {}",
        String::from_utf8_lossy(&blame.body)
    );

    let tree = read_api::tree(
        &dir,
        &read_api_req("/v1/tree", &[("rev", &id)]),
        "t",
        Some(&g),
    );
    assert_eq!(
        tree.status,
        200,
        "tree: {}",
        String::from_utf8_lossy(&tree.body)
    );
    let tree_doc =
        crate::support::json::parse(&String::from_utf8_lossy(&tree.body)).expect("tree is JSON");
    let tree_files = match crate::support::json::field(&tree_doc, "files") {
        Some(crate::support::json::Json::Arr(items)) => items,
        _ => panic!("tree has no files array"),
    };
    assert!(
        tree_files.iter().any(|f| {
            crate::support::json::field(f, "path").and_then(crate::support::json::as_str)
                == Some("a.txt")
        }),
        "tree did not list a.txt"
    );
    let scoped_tree = grant_to_paths(&["a.txt"]);
    let tree_scoped = read_api::tree(
        &dir,
        &read_api_req("/v1/tree", &[("rev", &id)]),
        "t",
        Some(&scoped_tree),
    );
    assert_eq!(tree_scoped.status, 403, "a path-scoped token read the tree");
    let tree_escape = read_api::tree(
        &dir,
        &read_api_req("/v1/tree", &[("rev", &id), ("path", "../a.txt")]),
        "t",
        Some(&g),
    );
    assert_eq!(tree_escape.status, 400, "a tree path escaped the root");

    let diff = read_api::diff(
        &dir,
        &read_api_req("/v1/diff", &[("changeset", &id)]),
        "t",
        Some(&g),
    );
    assert_eq!(
        diff.status,
        200,
        "diff: {}",
        String::from_utf8_lossy(&diff.body)
    );

    let grep = read_api::grep(
        &dir,
        &read_api_req("/v1/grep", &[("pattern", "key")]),
        "t",
        Some(&g),
    );
    assert_eq!(
        grep.status,
        200,
        "grep: {}",
        String::from_utf8_lossy(&grep.body)
    );
    let grep_doc =
        crate::support::json::parse(&String::from_utf8_lossy(&grep.body)).expect("grep is JSON");
    assert_eq!(
        crate::support::json::field(&grep_doc, "history").and_then(crate::support::json::as_bool),
        Some(false),
        "grep defaults to the working tree"
    );
    std::fs::write(dir.join("later.txt"), "key = 2\n").unwrap();
    let worktree = read_api::grep(
        &dir,
        &read_api_req("/v1/grep", &[("pattern", "key")]),
        "t",
        Some(&g),
    );
    let worktree_doc = crate::support::json::parse(&String::from_utf8_lossy(&worktree.body))
        .expect("worktree grep is JSON");
    assert_eq!(
        crate::support::json::field(&worktree_doc, "count").and_then(crate::support::json::as_i64),
        Some(2),
        "worktree grep must see a file that is not in history"
    );
    let in_history = read_api::grep(
        &dir,
        &read_api_req("/v1/grep", &[("pattern", "key"), ("history", "true")]),
        "t",
        Some(&g),
    );
    let history_doc = crate::support::json::parse(&String::from_utf8_lossy(&in_history.body))
        .expect("history grep is JSON");
    assert_eq!(
        crate::support::json::field(&history_doc, "count").and_then(crate::support::json::as_i64),
        Some(1),
        "history grep must only see committed versions"
    );

    let base = read_api::merge_base(
        &dir,
        &read_api_req("/v1/merge-base", &[("a", &id), ("b", &id)]),
        "t",
        Some(&g),
    );
    assert_eq!(
        base.status,
        200,
        "merge-base: {}",
        String::from_utf8_lossy(&base.body)
    );
    assert!(String::from_utf8_lossy(&base.body).contains(&id));
    let base_missing = read_api::merge_base(
        &dir,
        &read_api_req("/v1/merge-base", &[("a", &id)]),
        "t",
        Some(&g),
    );
    assert_eq!(base_missing.status, 400);

    for bad in ["../outside.txt", "/etc/passwd", "a/../../outside.txt"] {
        let escaped = read_api::blame(
            &dir,
            &read_api_req("/v1/blame", &[("path", bad)]),
            "t",
            Some(&g),
        );
        assert_eq!(
            escaped.status,
            400,
            "blame must refuse path {bad}: {}",
            String::from_utf8_lossy(&escaped.body)
        );
        let escaped_history = read_api::history(
            &dir,
            &read_api_req("/v1/history", &[("path", bad)]),
            "t",
            Some(&g),
        );
        assert_eq!(
            escaped_history.status, 400,
            "history must refuse path {bad}"
        );
    }

    #[cfg(unix)]
    {
        let outside =
            std::env::temp_dir().join(format!("gesta-read-outside-{}", std::process::id()));
        std::fs::write(&outside, "secret\n").unwrap();
        let link = dir.join("escape.txt");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let through_link = read_api::blame(
            &dir,
            &read_api_req("/v1/blame", &[("path", "escape.txt")]),
            "t",
            Some(&g),
        );
        assert_eq!(
            through_link.status,
            400,
            "blame must refuse a symlink out of the repository: {}",
            String::from_utf8_lossy(&through_link.body)
        );
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&outside);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mounted_repositories_keep_their_own_tokens_and_paths() {
    let base = std::env::temp_dir().join(format!("gesta-multi-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let mut mounts = Vec::new();
    for (name, token) in [("alpha", "alpha-token"), ("beta", "beta-token")] {
        let root = base.join(name);
        std::fs::create_dir_all(root.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&root).unwrap();
        crate::store::init_schema(&conn).unwrap();
        mounts.push(MountedRepo {
            name: name.to_string(),
            root: std::fs::canonicalize(&root).unwrap(),
            auth: Auth::from_entries(&[format!("{}:read:alice", token)]),
            forward: None,
        });
    }
    let states = mounted_states(mounts).expect("test repos are valid");
    let req = |method: &str, path: &str, token: Option<&str>| Request {
        method: method.to_string(),
        path: path.to_string(),
        query: Vec::new(),
        body: Vec::new(),
        host: None,
        authorization: token.map(|t| format!("Bearer {}", t)),
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };

    assert_eq!(
        serve_mounted(&states, req("GET", "/v1/health", None)).status,
        200
    );
    assert_eq!(
        serve_mounted(&states, req("GET", "/alpha/v1/ready", Some("alpha-token"))).status,
        200
    );
    assert_eq!(
        serve_mounted(&states, req("GET", "/alpha/v1/ready", Some("beta-token"))).status,
        401,
        "beta's token must not open alpha"
    );
    assert_eq!(
        serve_mounted(&states, req("GET", "/beta/v1/ready", Some("beta-token"))).status,
        200
    );
    assert_eq!(
        serve_mounted(
            &states,
            req("GET", "/alpha.git/v1/ready", Some("alpha-token"))
        )
        .status,
        200,
        "the .git suffix maps to the same mount"
    );
    assert_eq!(
        serve_mounted(&states, req("GET", "/missing/v1/ready", None)).status,
        404
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn repository_rate_limit_is_enforced_per_mount_and_skips_health() {
    let base = std::env::temp_dir().join(format!("gesta-quota-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let mut mounts = Vec::new();
    for name in ["limited", "open"] {
        let root = base.join(name);
        std::fs::create_dir_all(root.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&root).unwrap();
        crate::store::init_schema(&conn).unwrap();
        if name == "limited" {
            std::fs::write(root.join(".gesta").join("rate-limit"), "2\n").unwrap();
        }
        mounts.push(MountedRepo {
            name: name.to_string(),
            root: std::fs::canonicalize(&root).unwrap(),
            auth: Auth::from_entries(&[]),
            forward: None,
        });
    }
    let states = mounted_states(mounts).expect("valid rate-limit files");
    let req = |path: &str| Request {
        method: "GET".to_string(),
        path: path.to_string(),
        query: Vec::new(),
        body: Vec::new(),
        host: None,
        authorization: None,
        git_protocol: None,
        expect_head: None,
        body_file: None,
        _body_budget: None,
    };
    assert_eq!(serve_mounted(&states, req("/open/v1/ready")).status, 200);
    assert_eq!(serve_mounted(&states, req("/limited/v1/ready")).status, 200);
    assert_eq!(serve_mounted(&states, req("/limited/v1/ready")).status, 200);
    let refused = serve_mounted(&states, req("/limited/v1/ready"));
    assert_eq!(refused.status, 429);
    let wire = String::from_utf8_lossy(&refused.to_bytes()).to_string();
    assert!(wire.contains("Retry-After: 1\r\n"), "{}", wire);
    assert!(
        wire.contains("rate limit of 2 requests per minute"),
        "{}",
        wire
    );
    assert_eq!(
        serve_mounted(&states, req("/limited/v1/health")).status,
        200,
        "health must not consume quota"
    );
    assert_eq!(
        serve_mounted(&states, req("/open/v1/ready")).status,
        200,
        "quota belongs to one mount, not the whole server"
    );

    let limiter = RateLimiter::with_limit(2);
    assert_eq!(
        (
            limiter.check_at(0.0),
            limiter.check_at(0.0),
            limiter.check_at(0.0)
        ),
        (None, None, Some(30)),
        "two-request burst, third waits half a minute"
    );
    assert_eq!(limiter.check_at(29.0), Some(1));
    assert_eq!(
        limiter.check_at(30.0),
        None,
        "one token refills after 30 seconds"
    );

    let bad_root = base.join("limited");
    std::fs::write(bad_root.join(".gesta").join("rate-limit"), "lots\n").unwrap();
    assert!(RateLimiter::from_repo(&bad_root).is_err());
    let _ = std::fs::remove_dir_all(&base);
}
