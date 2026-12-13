//! The MCP surface is a wire contract: every tool result is an object that names its schema.
//!
//! `gesta_log` was the one tool that answered with a bare array. A list cannot carry `schema`, so it
//! broke the promise in `docs/json-contract.md` ("so does every MCP tool result") and an MCP client
//! that validates `structuredContent` rejects a non-object. The CLI keeps its bare array: that is the
//! shape `jq '.[0]'` already reads.

use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gesta")
}

fn repo(name: &str) -> PathBuf {
    let root = if cfg!(windows) {
        std::env::temp_dir()
    } else {
        PathBuf::from("/tmp")
    };
    let dir = root.join(format!("gesta-mcp-contract-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(bin())
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "init: {out:?}");
    std::fs::write(dir.join("f.txt"), b"one\n").unwrap();
    let out = Command::new(bin())
        .args(["commit", "-m", "one"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "commit: {out:?}");
    dir
}

fn mcp_call(dir: &Path, tool: &str, input: &str) -> std::process::Output {
    Command::new(bin())
        .args(["mcp", "call", tool, input, "--json"])
        .current_dir(dir)
        .output()
        .unwrap()
}

fn tool_names(dir: &Path) -> Vec<String> {
    let out = Command::new(bin())
        .args(["mcp", "call", "--list"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split('\t').next().map(|s| s.to_string()))
        .filter(|s| s.starts_with("gesta_"))
        .collect()
}

#[test]
fn every_tool_result_is_an_object_that_names_its_schema() {
    let dir = repo("shape");
    let names = tool_names(&dir);
    assert_eq!(names.len(), 25, "the surface changed size: {names:?}");
    let mut wrong = Vec::new();
    for name in &names {
        let out = mcp_call(&dir, name, "{}");
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = text.trim_start();
        let is_object = trimmed.starts_with('{');
        let has_schema = text.contains("\"schema\"") && text.contains("gesta@1");
        if !is_object || !has_schema {
            wrong.push((
                name.clone(),
                out.status.code(),
                text.chars().take(80).collect::<String>(),
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "tools that answered without a versioned object: {wrong:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn log_answers_with_changesets_and_a_count() {
    let dir = repo("log");
    let out = mcp_call(&dir, "gesta_log", "{\"limit\": 5}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "gesta_log: {out:?}");
    assert!(
        text.trim_start().starts_with('{'),
        "still a bare list: {text}"
    );
    assert!(text.contains("\"changesets\""), "no changesets key: {text}");
    assert!(
        text.contains("\"count\": 1"),
        "wrong count for one commit: {text}"
    );
    let cli = Command::new(bin())
        .args(["log", "--json"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let cli_text = String::from_utf8_lossy(&cli.stdout);
    assert!(
        cli_text.trim_start().starts_with('['),
        "the CLI pipe shape changed: {cli_text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
