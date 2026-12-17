//! `remote clone --sparse` over HTTP: only scoped paths arrive, and a push from that clone is refused.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn run(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_gesta"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("gesta runs")
}

fn ok(dir: &std::path::Path, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(
        out.status.success(),
        "{:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn sparse_http_clone_keeps_only_its_scope_and_refuses_push() {
    let base = std::env::temp_dir().join(format!("gesta-sparse-clone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let source = base.join("source");
    let dest = base.join("dest");
    std::fs::create_dir_all(source.join("keep")).unwrap();
    std::fs::create_dir_all(source.join("drop")).unwrap();
    std::fs::write(source.join("keep/a.txt"), "kept\n").unwrap();
    std::fs::write(source.join("drop/b.txt"), "dropped\n").unwrap();
    ok(&source, &["init"]);
    ok(
        &source,
        &["changeset", "create", "base", "--commit", "--json"],
    );

    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let child = Command::new(env!("CARGO_BIN_EXE_gesta"))
        .args(["serve", "--port", &port.to_string()])
        .current_dir(&source)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("serve starts");
    let _server = Server(child);
    let mut ready = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(ready, "serve did not listen on 127.0.0.1:{port}");

    let url = format!("http://127.0.0.1:{port}");
    ok(
        &base,
        &[
            "remote",
            "clone",
            &url,
            dest.to_str().unwrap(),
            "--sparse",
            "keep",
        ],
    );
    assert!(dest.join("keep/a.txt").is_file());
    assert!(
        !dest.join("drop/b.txt").exists(),
        "path outside the sparse scope was checked out"
    );

    let push = run(&dest, &["remote", "push", "origin"]);
    assert!(!push.status.success(), "push from a sparse clone must fail");
    let err = String::from_utf8_lossy(&push.stderr);
    assert!(err.contains("sparse clone"), "unexpected push error: {err}");

    let _ = std::fs::remove_dir_all(&base);
}
