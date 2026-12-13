//! MCP server over stdio.
//!
//! Speaks JSON-RPC 2.0 on stdin/stdout, one message per line, which is what the
//! stdio transport of the Model Context Protocol expects. Tools are declared once
//! in `tool_definitions` and dispatched in `call_tool`, so adding a tool means
//! touching both in one place.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::store::{branch_head, current_branch, get_object, hash_at_point};
use crate::support::json::{self, field, Json};
use crate::ZResult;
use crate::{repo, repo::history, store};

/// Protocol version this server implements.
pub const PROTOCOL_VERSION: &str = "2026-07-28";

/// Tool definitions, in a fixed order so clients can cache the list.
pub fn tool_definitions() -> Json {
    Json::arr(vec![
        tool(
            "gesta_status",
            "Repository state: current branch, head changeset, pending changesets and the files that differ from the head.",
            Json::obj(vec![("type", Json::str("object")), ("properties", Json::obj(vec![]))]),
        ),
        tool(
            "gesta_log",
            "List changesets, newest first.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("limit", Json::obj(vec![("type", Json::str("integer")), ("description", Json::str("How many changesets to return, default 20."))])),
                        ("branch", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Branch name, default the current branch."))])),
                    ]),
                ),
            ]),
        ),
        tool(
            "gesta_ls",
            "List the files a revision holds, so a path can be named without guessing. Use this before reading or editing anything: it answers what exists at that point.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("rev", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Branch, tag or changeset. Default the current branch."))])),
                        ("path", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Only paths under this prefix."))])),
                    ]),
                ),
            ]),
        ),
        tool(
            "gesta_read_file",
            "Read a file from the repository without checking it out. Pass a changeset or branch to read an older version.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("path", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Repository relative path."))])),
                        ("rev", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Changeset id or branch name. Defaults to the current branch head."))])),
                    ]),
                ),
                ("required", Json::arr(vec![Json::str("path")])),
            ]),
        ),
        tool(
            "gesta_blame",
            "Line ownership for a file: which changeset and author introduced each line.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![("path", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Repository relative path."))]))]),
                ),
                ("required", Json::arr(vec![Json::str("path")])),
            ]),
        ),
        tool(
            "gesta_diff",
            "Structured diff for one changeset, or for the working tree against the current branch.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("changeset", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Changeset id. Omit to diff the working tree."))])),
                    ]),
                ),
            ]),
        ),
        tool(
            "gesta_merge_conflicts",
            "Report what merging a branch would conflict on, with both sides and line numbers, without touching anything.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("source", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Branch to merge from."))])),
                        ("target", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Branch to merge into, default the current branch."))])),
                    ]),
                ),
                ("required", Json::arr(vec![Json::str("source")])),
            ]),
        ),
        tool(
            "gesta_brief",
            "Everything a session needs before its first edit, in one call: branch, head, whether a rebase or merge stopped, pending changesets, stale snapshots, stashes and how many files differ from the head. Start here. Read only: to act, call gesta_fix.",
            Json::obj(vec![
                ("type", Json::str("object")),
                ("properties", Json::obj(vec![])),
            ]),
        ),
        tool(
            "gesta_fix",
            "Do the safe part of what gesta_brief reports: commit a snapshot that matches the disk exactly, and drop one the disk has moved past. Refuses a stopped rebase, an unresolved conflict, or uncommitted work no snapshot describes, naming the command instead. Set stash to true to set uncommitted work aside rather than refuse it.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![(
                        "stash",
                        Json::obj(vec![
                            ("type", Json::str("boolean")),
                            ("description", Json::str("Set uncommitted work aside as a stash instead of refusing it.")),
                        ]),
                    )]),
                ),
            ]),
        ),
        tool(
            "gesta_grep",
            "Find text. With history true it searches every recorded version, including text that was deleted, and returns the changeset that holds each match.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("pattern", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Text to find."))])),
                        ("history", Json::obj(vec![("type", Json::str("boolean")), ("description", Json::str("Search every recorded version instead of the files on disk."))])),
                        ("word", Json::obj(vec![("type", Json::str("boolean")), ("description", Json::str("Match whole words only."))])),
                        ("ignore_case", Json::obj(vec![("type", Json::str("boolean")), ("description", Json::str("Case insensitive."))])),
                        ("path", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Only paths starting with this prefix."))])),
                    ]),
                ),
                ("required", Json::arr(vec![Json::str("pattern")])),
            ]),
        ),
        tool(
            "gesta_create_changeset",
            "Snapshot the working tree as a pending changeset. Nothing is committed until gesta_commit.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("message", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Changeset message."))])),
                        ("author", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Author name, default agent."))])),
                    ]),
                ),
                ("required", Json::arr(vec![Json::str("message")])),
            ]),
        ),
        tool(
            "gesta_branch_list",
            "List branches with their head and creation time, and say which one is current.",
            Json::obj(vec![
                ("type", Json::str("object")),
                ("properties", Json::obj(vec![])),
            ]),
        ),
        tool(
            "gesta_branch_create",
            "Create a branch at the head of another branch, without switching to it.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("name", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("New branch name."))])),
                        ("from", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Branch to start from, default the current branch."))])),
                    ]),
                ),
                ("required", Json::arr(vec![Json::str("name")])),
            ]),
        ),
        tool(
            "gesta_branch_switch",
            "Move the working tree to another branch. Refused when uncommitted work would be overwritten.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![("name", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Branch to switch to."))]))]),
                ),
                ("required", Json::arr(vec![Json::str("name")])),
            ]),
        ),
        tool(
            "gesta_stash_save",
            "Set the working tree aside and reset it to the head. Name paths to stash only those files.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("message", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Label for the stash, default wip."))])),
                        ("author", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Author name, default agent."))])),
                        ("paths", Json::obj(vec![("type", Json::str("array")), ("items", Json::obj(vec![("type", Json::str("string"))])), ("description", Json::str("Stash only these paths."))])),
                    ]),
                ),
            ]),
        ),
        tool(
            "gesta_stash_list",
            "List saved stashes, newest first.",
            Json::obj(vec![
                ("type", Json::str("object")),
                ("properties", Json::obj(vec![])),
            ]),
        ),
        tool(
            "gesta_stash_pop",
            "Write a stash back onto the working tree. Refuses a path the working tree changed since.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![("id", Json::obj(vec![("type", Json::str("integer")), ("description", Json::str("Stash id, default the newest."))]))]),
                ),
            ]),
        ),
        tool(
            "gesta_undo",
            "Undo the newest operation and put the refs back. keep true leaves the files on disk as they are.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![("keep", Json::obj(vec![("type", Json::str("boolean")), ("description", Json::str("Undo the ref change but keep the working tree."))]))]),
                ),
            ]),
        ),
        tool(
            "gesta_redo",
            "Put back the most recently undone operation.",
            Json::obj(vec![
                ("type", Json::str("object")),
                ("properties", Json::obj(vec![])),
            ]),
        ),
        tool(
            "gesta_ops",
            "Show the operation log, newest first: what changed, when, and what it targeted.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![("limit", Json::obj(vec![("type", Json::str("integer")), ("description", Json::str("How many entries, default 20."))]))]),
                ),
            ]),
        ),
        tool(
            "gesta_commit",
            "Commit a pending changeset and move the branch head.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![("id", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Changeset id returned by gesta_create_changeset."))]))]),
                ),
                ("required", Json::arr(vec![Json::str("id")])),
            ]),
        ),
        tool(
            "gesta_checkpoint",
            "Record the working tree where it stands, without touching it, so a session that dies can resume. Returns null when nothing changed since the last checkpoint.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("note", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Why this checkpoint was taken."))])),
                        ("session", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Agent session id. Defaults to GESTA_SESSION."))])),
                    ]),
                ),
            ]),
        ),
        tool(
            "gesta_checkpoint_list",
            "List checkpoints, newest first. Filter by session to see one agent run.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![
                        ("session", Json::obj(vec![("type", Json::str("string")), ("description", Json::str("Only this session's checkpoints."))])),
                    ]),
                ),
            ]),
        ),
        tool(
            "gesta_checkpoint_restore",
            "Write a checkpoint's tree back to disk. Leaves the branch head and every commit alone.",
            Json::obj(vec![
                ("type", Json::str("object")),
                ("properties", Json::obj(vec![
                    ("id", Json::obj(vec![("type", Json::str("integer")), ("description", Json::str("Checkpoint id from gesta_checkpoint_list."))])),
                ])),
                ("required", Json::arr(vec![Json::str("id")])),
            ]),
        ),
        tool(
            "gesta_history",
            "Every version of one path, newest first, following renames: what changed it, when, and by whom.",
            Json::obj(vec![
                ("type", Json::str("object")),
                (
                    "properties",
                    Json::obj(vec![("path", Json::obj(vec![
                        ("type", Json::str("string")),
                        ("description", Json::str("Path relative to the repository root.")),
                    ]))]),
                ),
                ("required", Json::arr(vec![Json::str("path")])),
            ]),
        ),
    ])
}

/// Per-tool hints a client uses before it asks a person for permission. A read tool that claims
/// `readOnlyHint` can run without a prompt; a tool that moves the head cannot.
fn annotations(name: &str) -> Json {
    let read_only = matches!(
        name,
        "gesta_status"
            | "gesta_log"
            | "gesta_ls"
            | "gesta_read_file"
            | "gesta_blame"
            | "gesta_diff"
            | "gesta_merge_conflicts"
            | "gesta_brief"
            | "gesta_grep"
            | "gesta_history"
            | "gesta_branch_list"
            | "gesta_stash_list"
            | "gesta_ops"
            | "gesta_checkpoint_list"
    );
    Json::obj(vec![
        ("readOnlyHint", Json::Bool(read_only)),
        (
            "destructiveHint",
            Json::Bool(matches!(
                name,
                "gesta_fix"
                    | "gesta_commit"
                    | "gesta_branch_switch"
                    | "gesta_stash_save"
                    | "gesta_stash_pop"
                    | "gesta_undo"
                    | "gesta_redo"
            )),
        ),
        ("idempotentHint", Json::Bool(read_only)),
        ("openWorldHint", Json::Bool(false)),
    ])
}

fn tool(name: &str, description: &str, schema: Json) -> Json {
    Json::obj(vec![
        ("name", Json::str(name)),
        ("description", Json::str(description)),
        ("inputSchema", schema),
        ("annotations", annotations(name)),
    ])
}

/// A tool schema that grows past this is too expensive to send on every model call. The gate
/// measures the real catalog; this bound exists so a future tool cannot quietly double it.
pub const MAX_TOOL_SCHEMA: usize = 64 * 1024;
/// The whole catalog, before pagination. mcpfs picked 64 MiB because it merges many servers;
/// gesta has one repository, so 256 KiB is already generous.
pub const MAX_CATALOG: usize = 256 * 1024;
const PAGE_TOOLS: usize = 8;

fn page_tools(all: &[Json], cursor: Option<&str>) -> (Vec<Json>, Option<String>) {
    let start = cursor
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0)
        .min(all.len());
    let end = (start + PAGE_TOOLS).min(all.len());
    let next = (end < all.len()).then(|| end.to_string());
    (all[start..end].to_vec(), next)
}

/// The longest line the server will read. A client that never sends a newline would otherwise grow
/// one line until the process runs out of memory, and a runaway local agent is exactly the caller
/// this server has.
const MAX_LINE: usize = 8 * 1024 * 1024;

/// Read and discard the remainder of an overlong line.
///
/// The bounded read that refused the line stopped somewhere inside it. The rest is still in the
/// stream, and if it were left there it would arrive on the next round and be parsed as a message of
/// its own - so text the client meant as a continuation could become a valid request (#319). This
/// drains to the newline that ended the line the refusal was about.
///
/// Draining through a fixed buffer, rather than reading the line into a `Vec`, keeps the memory cost
/// bounded: the cap that refused the line exists because the line may be endless, and draining must
/// not undo that.
///
/// Returns `None` when the line was drained and the loop should carry on, `Some(())` when the stream
/// ended while draining and the server should stop.
fn drain_to_newline<R: std::io::BufRead>(reader: &mut R) -> ZResult<Option<()>> {
    let mut sink = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read_until(b'\n', &mut sink) {
            Ok(0) => return Ok(Some(())),
            Ok(n) => n,
            Err(e) => return Err(crate::bad(format!("reading stdin failed: {}", e))),
        };
        if sink[..n].last() == Some(&b'\n') {
            return Ok(None);
        }
    }
}

/// Run the server on stdin/stdout until the client closes the stream.
///
/// A malformed line is answered with a parse error and the loop continues. `BufRead::lines` yields
/// `Err` on a line that is not valid UTF-8, and the earlier `while let Some(Ok(line))` shape ended
/// the loop on the first such line: the server returned `Ok(())` and vanished, which the client saw
/// as a dead subprocess with no diagnostic anywhere.
pub fn serve_stdio(root: &Path) -> ZResult<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut reader = std::io::BufReader::new(stdin.lock());
    let mut buf: Vec<u8> = Vec::new();
    // Subscriptions outlive a single message, so the list lives here and the watcher thread reads
    // it. The thread writes its own line to stdout, one write per notification.
    let watch = Arc::new(Mutex::new(WatchList::default()));
    spawn_watcher(root.to_path_buf(), Arc::clone(&watch));

    loop {
        buf.clear();
        // A bounded read, so one endless line cannot take the process with it.
        let read = match reader
            .by_ref()
            .take(MAX_LINE as u64)
            .read_until(b'\n', &mut buf)
        {
            Ok(0) => break,
            Ok(n) => n,
            // The stream itself failed. There is nothing left to read, and saying so beats a silent
            // exit that looks like the client hung up.
            Err(e) => return Err(crate::bad(format!("reading stdin failed: {}", e))),
        };
        if read == buf.len() && buf.last() != Some(&b'\n') && buf.len() >= MAX_LINE {
            // A line longer than the cap: refuse it and keep the connection, because the client may
            // recover and the alternative is dying on one bad message.
            //
            // Then drain to the end of that line (#319). The bounded read stopped inside it, and
            // without draining, the REST of the overlong line arrived on the next round and was parsed
            // as a message in its own right - text the client wrote as a continuation could become a
            // valid JSON-RPC call. Draining with a buffer means an endless line still costs bounded
            // memory, which is the property the cap was there for.
            let _ = writeln!(
                stdout,
                "{}",
                error_response(Json::Null, -32700, "parse error: line too long").render()
            );
            let _ = stdout.flush();
            if let Some(done) = drain_to_newline(&mut reader)? {
                return Ok(done);
            }
            continue;
        }
        let text = match std::str::from_utf8(&buf) {
            Ok(t) => t.trim(),
            Err(_) => {
                // Invalid UTF-8 is a client bug, not a reason to die. JSON-RPC has one code for "I
                // could not read this message".
                let _ = writeln!(
                    stdout,
                    "{}",
                    error_response(Json::Null, -32700, "parse error: line is not valid UTF-8")
                        .render()
                );
                let _ = stdout.flush();
                continue;
            }
        };
        if text.is_empty() {
            continue;
        }
        // The lock is held for the request only, never across the write, so a slow client cannot
        // stall the watcher and the watcher cannot stall a response.
        let response = {
            let mut guard = watch.lock().unwrap_or_else(|e| e.into_inner());
            handle_line_with(root, text, &mut guard)
        };
        if let Some(r) = response {
            writeln!(stdout, "{}", r.render())?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Handle one JSON-RPC message with no subscription state behind it. `None` means "no response".
///
/// The server proper calls [`handle_line_with`]; this wrapper is for tests that handle one message
/// at a time, where a subscription would be answered and then dropped with the state.
#[cfg(test)]
pub fn handle_line(root: &Path, line: &str) -> Option<Json> {
    let mut watch = WatchList::default();
    handle_line_with(root, line, &mut watch)
}

/// Handle one JSON-RPC message, keeping subscription state in `watch`.
pub fn handle_line_with(root: &Path, line: &str, watch: &mut WatchList) -> Option<Json> {
    let req = match json::parse(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(error_response(
                Json::Null,
                -32700,
                &format!("parse error: {}", e),
            ));
        }
    };

    let id = field(&req, "id").cloned().unwrap_or(Json::Null);
    let method = match field(&req, "method").and_then(json::as_str) {
        Some(m) => m.to_string(),
        None => {
            // No method: a response to something we never sent. Ignore it.
            return None;
        }
    };

    // A request without an id is a notification, and must not be answered.
    let is_notification = field(&req, "id").is_none();

    let result = match method.as_str() {
        "initialize" => Ok(initialize_result()),
        "notifications/initialized" => return None,
        // Cache hints, because a tool catalog is sent with every request.
        //
        // A client that cannot cache the catalog pays for all of it on every model call, including
        // the tools it never invokes. The list here changes only when the binary changes, so the
        // TTL is long and the scope is private: two processes of the same build agree, and a
        // client is free to keep the answer for as long as it holds the connection.
        // One call that answers what the server can do, for a client that wants to know before it
        // asks for anything. The spec makes it optional; a client that skips it costs one extra
        // round trip on its first real call, and a client that uses it can size its own budget.
        "server/discover" => Ok(Json::obj(vec![
            ("protocolVersion", Json::str(PROTOCOL_VERSION)),
            (
                "serverInfo",
                Json::obj(vec![
                    ("name", Json::str("gesta")),
                    ("version", Json::str(env!("CARGO_PKG_VERSION"))),
                ]),
            ),
            (
                "capabilities",
                Json::obj(vec![
                    (
                        "tools",
                        Json::obj(vec![("listChanged", Json::Bool(false))]),
                    ),
                    (
                        "resources",
                        Json::obj(vec![
                            ("subscribe", Json::Bool(true)),
                            ("listChanged", Json::Bool(false)),
                        ]),
                    ),
                ]),
            ),
            (
                "instructions",
                Json::str(
                    "A version-control server. Read `gesta_brief` first in a new session: it reports \
                     the branch, the head, what is pending, and what the repository is waiting for, \
                     in one call. `gesta_status` reports state; `gesta_brief` reports what to do next.",
                ),
            ),
        ])),
        "tools/list" => {
            let params = field(&req, "params").cloned().unwrap_or(Json::Null);
            tools_list(&params)
        }
        "resources/list" => resources_list(root),
        "resources/templates/list" => Ok(resources_templates()),
        "resources/read" => {
            let params = field(&req, "params").cloned().unwrap_or(Json::Null);
            resources_read(root, &params)
        }
        "resources/subscribe" => {
            let params = field(&req, "params").cloned().unwrap_or(Json::Null);
            subscribe(root, watch, &params)
        }
        "resources/unsubscribe" => {
            let params = field(&req, "params").cloned().unwrap_or(Json::Null);
            unsubscribe(watch, &params)
        }
        "tools/call" => {
            let params = field(&req, "params").cloned().unwrap_or(Json::Null);
            call_tool(root, &params)
        }
        "ping" => Ok(Json::obj(vec![])),
        other => Err((-32601, format!("method not found: {}", other))),
    };

    if is_notification {
        return None;
    }

    Some(match result {
        Ok(value) => {
            // MCP 2026-07-28 requires a `resultType` on every successful result, including the
            // initialize and tool-call payloads. A client that implements the schema refuses a
            // missing field; older clients treat it as an unknown key.
            let value = match value {
                Json::Obj(mut m) => {
                    m.entry("resultType".to_string())
                        .or_insert_with(|| Json::str("complete"));
                    Json::Obj(m)
                }
                other => other,
            };
            Json::obj(vec![
                ("jsonrpc", Json::str("2.0")),
                ("id", id),
                ("result", value),
            ])
        }
        Err((code, msg)) => error_response(id, code, &msg),
    })
}

fn error_response(id: Json, code: i64, message: &str) -> Json {
    Json::obj(vec![
        ("jsonrpc", Json::str("2.0")),
        ("id", id),
        (
            "error",
            Json::obj(vec![
                ("code", Json::Int(code)),
                ("message", Json::str(message)),
            ]),
        ),
    ])
}

fn initialize_result() -> Json {
    Json::obj(vec![
        ("protocolVersion", Json::str(PROTOCOL_VERSION)),
        (
            "capabilities",
            Json::obj(vec![
                ("tools", Json::obj(vec![("listChanged", Json::Bool(false))])),
                (
                    "resources",
                    Json::obj(vec![
                        ("subscribe", Json::Bool(true)),
                        ("listChanged", Json::Bool(false)),
                    ]),
                ),
            ]),
        ),
        (
            "serverInfo",
            Json::obj(vec![
                ("name", Json::str("gesta")),
                ("version", Json::str(env!("CARGO_PKG_VERSION"))),
            ]),
        ),
    ])
}

fn tools_list(params: &Json) -> Result<Json, ToolError> {
    let all = match tool_definitions() {
        Json::Arr(items) => items,
        _ => return Err((-32603, "tool catalog is not an array".to_string())),
    };
    if let Some(big) = all
        .iter()
        .find(|tool| tool.render().len() > MAX_TOOL_SCHEMA)
    {
        let name = field(big, "name").and_then(json::as_str).unwrap_or("?");
        return Err((
            -32603,
            format!("tool schema for {} exceeds {} bytes", name, MAX_TOOL_SCHEMA),
        ));
    }
    let total = Json::Arr(all.clone()).render().len();
    let cursor = field(params, "cursor").and_then(json::as_str);
    let (tools, next) = if total > MAX_CATALOG {
        page_tools(&all, cursor)
    } else {
        (all, None)
    };
    let mut out = vec![
        ("tools", Json::Arr(tools)),
        ("ttlMs", Json::int(3_600_000)),
        ("cacheScope", Json::str("private")),
    ];
    if let Some(next) = next {
        out.push(("nextCursor", Json::str(next)));
    }
    Ok(Json::obj(out))
}

fn resources_templates() -> Json {
    Json::obj(vec![
        (
            "resourceTemplates",
            Json::arr(vec![
                Json::obj(vec![
                    ("uriTemplate", Json::str("gesta://head/{+path}")),
                    ("name", Json::str("head file")),
                    (
                        "description",
                        Json::str("A file at the current branch head. Read only."),
                    ),
                    ("mimeType", Json::str("text/plain")),
                ]),
                Json::obj(vec![
                    (
                        "uriTemplate",
                        Json::str("gesta://changeset/{changeset}/{+path}"),
                    ),
                    ("name", Json::str("changeset file")),
                    (
                        "description",
                        Json::str("A file at a specific changeset. Read only."),
                    ),
                    ("mimeType", Json::str("text/plain")),
                ]),
                Json::obj(vec![
                    ("uriTemplate", Json::str("gesta://branch/{branch}/{+path}")),
                    ("name", Json::str("branch file")),
                    (
                        "description",
                        Json::str("A file at a branch head. Read only."),
                    ),
                    ("mimeType", Json::str("text/plain")),
                ]),
            ]),
        ),
        ("ttlMs", Json::int(0)),
        ("cacheScope", Json::str("private")),
    ])
}

fn resources_list(root: &Path) -> Result<Json, ToolError> {
    let conn = store::open_db(root).map_err(|e| (-32603, e.to_string()))?;
    store::init_schema(&conn).map_err(|e| (-32603, e.to_string()))?;
    let branch = current_branch(&conn).map_err(|e| (-32603, e.to_string()))?;
    let Some(head) = branch_head(&conn, &branch).map_err(|e| (-32603, e.to_string()))? else {
        return Ok(Json::obj(vec![("resources", Json::arr(vec![]))]));
    };
    let tree = crate::store::tree_at(&conn, &head).map_err(|e| (-32603, e.to_string()))?;
    // Only root files are concrete resources. Directories are reached through the templates,
    // so a repository with a million files never turns one list call into a million entries.
    let mut names: Vec<String> = tree
        .into_iter()
        .map(|(path, _)| path)
        .filter(|path| !path.contains('/'))
        .collect();
    names.sort();
    names.dedup();
    names.truncate(256);
    Ok(Json::obj(vec![(
        "resources",
        Json::arr(
            names
                .into_iter()
                .map(|path| {
                    Json::obj(vec![
                        (
                            "uri",
                            Json::str(format!("gesta://head/{}", encode_path(&path))),
                        ),
                        ("name", Json::str(path)),
                        ("mimeType", Json::str("text/plain")),
                    ])
                })
                .collect(),
        ),
    )]))
}

fn resources_read(root: &Path, params: &Json) -> Result<Json, ToolError> {
    let uri = arg_str(params, "uri").ok_or((-32602, "resources/read needs a uri".to_string()))?;
    let (rev, path) = parse_resource_uri(&uri).map_err(|e| (-32602, e))?;
    let conn = store::open_db(root).map_err(|e| (-32603, e.to_string()))?;
    store::init_schema(&conn).map_err(|e| (-32603, e.to_string()))?;
    let rev = if rev == "head" {
        current_branch(&conn).map_err(|e| (-32603, e.to_string()))?
    } else {
        rev
    };
    let cs = crate::store::resolve_rev(&conn, &rev)
        .map_err(|e| (-32603, e.to_string()))?
        .ok_or((-32602, format!("no such branch, tag or changeset: {}", rev)))?;
    let hash = hash_at_point(&conn, &path, &cs)
        .map_err(|e| (-32603, e.to_string()))?
        .ok_or((-32602, format!("{} does not exist at {}", path, rev)))?;
    let bytes =
        crate::store::get_object_bytes(&conn, &hash).map_err(|e| (-32603, e.to_string()))?;
    let immutable = uri.starts_with("gesta://changeset/");
    let mut pairs: Vec<(&str, Json)> = match String::from_utf8(bytes.clone()) {
        Ok(text) => vec![
            ("uri", Json::str(uri.clone())),
            ("mimeType", Json::str("text/plain")),
            ("text", Json::str(text)),
        ],
        Err(_) => vec![
            ("uri", Json::str(uri.clone())),
            ("mimeType", Json::str("application/octet-stream")),
            (
                "blob",
                Json::str(crate::transport::remote::enc_base64(&bytes)),
            ),
        ],
    };
    // The uri alone cannot tell a client whether the answer changed: `gesta://head/a.txt` names the
    // same resource before and after a commit. The object hash is the content, so it is the one key
    // that moves exactly when the bytes do, and a client that keeps it can skip re-rendering an
    // unchanged file. The changeset id next to it says which snapshot the key belongs to.
    pairs.push((
        "_meta",
        Json::obj(vec![
            ("gesta/blob", Json::str(hash.clone())),
            ("gesta/changeset", Json::str(cs.clone())),
        ]),
    ));
    // A changeset is immutable, so its bytes may be held for an hour. Head and branch names move,
    // so they are revalidated on every read: the key makes that revalidation cheap on the client.
    let ttl = if immutable { 3_600_000 } else { 0 };
    Ok(Json::obj(vec![
        ("contents", Json::arr(vec![Json::obj(pairs)])),
        ("ttlMs", Json::int(ttl)),
        ("cacheScope", Json::str("private")),
    ]))
}

/// A resource a client asked to be told about, with the key it last saw.
///
/// The key is the object hash, not the changeset: a new commit that leaves the bytes alone is not
/// an update a client needs to act on, and firing one trains it to ignore the signal.
pub struct Watched {
    uri: String,
    key: String,
}

#[derive(Default)]
pub struct WatchList {
    entries: Vec<Watched>,
}

impl WatchList {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The content key of a resource, or why it cannot be read right now.
///
/// A missing file is not an error the watcher reports: it is a change. The sentinel below is
/// outside any hash this store produces, so a file that comes back also counts as a change, and a
/// file that stays gone is announced exactly once.
const GONE: &str = "-";

fn resource_key(root: &Path, uri: &str) -> Result<String, ToolError> {
    let (rev, path) = parse_resource_uri(uri).map_err(|e| (-32602, e))?;
    let conn = store::open_db(root).map_err(|e| (-32603, e.to_string()))?;
    store::init_schema(&conn).map_err(|e| (-32603, e.to_string()))?;
    let rev = if rev == "head" {
        current_branch(&conn).map_err(|e| (-32603, e.to_string()))?
    } else {
        rev
    };
    let cs = crate::store::resolve_rev(&conn, &rev)
        .map_err(|e| (-32603, e.to_string()))?
        .ok_or((-32602, format!("no such branch, tag or changeset: {}", rev)))?;
    match hash_at_point(&conn, &path, &cs) {
        Ok(Some(hash)) => Ok(hash),
        Ok(None) => Ok(GONE.to_string()),
        Err(e) => Err((-32603, e.to_string())),
    }
}

fn subscribe(root: &Path, watch: &mut WatchList, params: &Json) -> Result<Json, ToolError> {
    let uri =
        arg_str(params, "uri").ok_or((-32602, "resources/subscribe needs a uri".to_string()))?;
    // Resolve before recording, so a typo is refused at the call and does not sit in the list
    // looking successful for the rest of the session.
    let key = resource_key(root, &uri)?;
    if key == GONE {
        // The watcher treats a file that disappears as a change, but a subscription may only be
        // made to something that is there now.
        return Err((-32602, format!("nothing at {}", uri)));
    }
    match watch.entries.iter_mut().find(|e| e.uri == uri) {
        // Subscribing twice is idempotent, and refreshes the key so the next change still fires.
        Some(entry) => entry.key = key,
        None => watch.entries.push(Watched { uri, key }),
    }
    Ok(Json::obj(vec![]))
}

fn unsubscribe(watch: &mut WatchList, params: &Json) -> Result<Json, ToolError> {
    let uri =
        arg_str(params, "uri").ok_or((-32602, "resources/unsubscribe needs a uri".to_string()))?;
    watch.entries.retain(|e| e.uri != uri);
    Ok(Json::obj(vec![]))
}

/// Compare every watched resource with the key it had, and report the ones that moved.
///
/// This is a pure step over the list plus the store, so the thread that calls it and the test that
/// calls it exercise the same code.
pub fn updates(root: &Path, watch: &mut WatchList) -> Vec<Json> {
    let mut out = Vec::new();
    for entry in watch.entries.iter_mut() {
        let now = match resource_key(root, &entry.uri) {
            Ok(k) => k,
            // A store that vanished or a database that will not open is not a reason to end the
            // watcher; the next tick tries again and the client hears nothing false.
            Err(_) => continue,
        };
        if now == entry.key {
            continue;
        }
        entry.key = now.clone();
        out.push(Json::obj(vec![
            ("jsonrpc", Json::str("2.0")),
            ("method", Json::str("notifications/resources/updated")),
            (
                "params",
                Json::obj(vec![
                    ("uri", Json::str(entry.uri.clone())),
                    ("_meta", Json::obj(vec![("gesta/blob", Json::str(now))])),
                ]),
            ),
        ]));
    }
    out
}

/// Watch the subscribed resources in the background and write an update when one moves.
///
/// 250 ms is the cost of one statement against a local SQLite file, and it is below the time a
/// person takes to read the result of their own edit. Stdout writes are a single `writeln!` per
/// notification, so a notification cannot land inside a response line.
pub fn spawn_watcher(root: PathBuf, watch: Arc<Mutex<WatchList>>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let notes = {
            let mut guard = match watch.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if guard.is_empty() {
                continue;
            }
            updates(&root, &mut guard)
        };
        if notes.is_empty() {
            continue;
        }
        let mut out = std::io::stdout();
        for note in notes {
            let _ = writeln!(out, "{}", note.render());
        }
        let _ = out.flush();
    });
}

fn encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn decode_path(path: &str) -> Result<String, String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("resource path has a truncated percent escape".to_string());
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| "resource path has a malformed percent escape".to_string())?;
            let byte = u8::from_str_radix(hex, 16)
                .map_err(|_| "resource path has a malformed percent escape".to_string())?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "resource path is not UTF-8".to_string())
}

/// `gesta://head/PATH`, `gesta://changeset/ID/PATH` and `gesta://branch/NAME/PATH` are the only
/// concrete resource shapes. The branch name cannot contain a slash; a path can.
fn parse_resource_uri(uri: &str) -> Result<(String, String), String> {
    let rest = uri
        .strip_prefix("gesta://")
        .ok_or_else(|| format!("unsupported resource uri: {}", uri))?;
    let (kind, rest) = rest
        .split_once('/')
        .ok_or_else(|| format!("resource uri needs a path: {}", uri))?;
    let (rev, path, branch_like) = match kind {
        "head" => ("head".to_string(), rest.to_string(), false),
        "changeset" | "branch" => {
            let (rev, path) = rest
                .split_once('/')
                .ok_or_else(|| format!("resource uri needs a revision and a path: {}", uri))?;
            // A branch name may contain a slash. The template encodes it as %2F, and decoding the
            // revision here keeps `feature%2Fx` one name instead of splitting it into two.
            (decode_path(rev)?, path.to_string(), kind == "branch")
        }
        _ => return Err(format!("unsupported resource uri: {}", uri)),
    };
    let path = decode_path(&path)?;
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(format!("resource path escapes the repository: {}", uri));
    }
    if rev.is_empty() || (!branch_like && rev.contains('/')) {
        return Err(format!("resource revision is invalid: {}", uri));
    }
    Ok((rev, path))
}

type ToolError = (i64, String);

/// Prefix a tool uses to mark a failure as the caller's argument rather than the server's state.
///
/// A prefix rather than a second error type: the distinction has to survive twelve tool functions,
/// and what matters is the code the client receives, not the type this file uses to carry it. The
/// prefix is stripped before the message reaches the client, so it never appears in an error.
const PARAM_ERROR: &str = "params: ";

/// Turn a repository error into a tool error, keeping the distinction the exit codes already make.
///
/// A tool that returns `-32603` tells a client "the server broke"; `-32602` tells it "fix the call".
/// The CLI has carried that distinction for longer than the MCP surface has existed - `Code::Usage`
/// exits 2, everything else exits 1 - and three tools dropped it by calling `.map_err(|e|
/// e.to_string())` and losing the code. Measured before this: `stash pop`, `undo` and `redo` with
/// nothing to act on each answered `-32603`, while the same three commands on the command line exit 2
/// with a message a person is meant to read and act on.
///
/// Only `Code::Usage` is remapped. A missing argument is already carried as a `params:` prefix by the
/// tool functions; this makes the state-shaped usage failures travel the same way.
fn state_error(e: Box<dyn std::error::Error>) -> String {
    let code = crate::support::error::code_of(e.as_ref());
    let text = e.to_string();
    if matches!(code, crate::support::error::Code::Usage) {
        format!("{PARAM_ERROR}{text}")
    } else {
        text
    }
}

fn call_tool(root: &Path, params: &Json) -> Result<Json, ToolError> {
    let name = field(params, "name")
        .and_then(json::as_str)
        .ok_or((-32602, "tools/call needs a tool name".to_string()))?;
    let args = field(params, "arguments").cloned().unwrap_or(Json::Null);

    let conn = store::open_db(root).map_err(|e| (-32603, e.to_string()))?;
    store::init_schema(&conn).map_err(|e| (-32603, e.to_string()))?;

    // Tools are named for the project. A client configured before the rename
    // still sends the old prefix, so it is mapped onto the same handler rather
    // than failing with "unknown tool".
    let name = name
        .strip_prefix("zenforge_")
        .map(|rest| format!("gesta_{}", rest))
        .unwrap_or(name.to_string());
    let name = name.as_str();

    // A write tool is where a session dies mid-run: the store is durable, the worktree is not.
    // Recording the tree before the write costs one changed-file hash and gives the next process a
    // place to return to. It never fails the tool: a checkpoint that cannot be taken is not a reason
    // to refuse the edit the caller asked for.
    if WRITE_TOOLS.contains(&name) {
        let session = std::env::var("GESTA_SESSION").ok();
        let _ = repo::checkpoint::save(&conn, root, session.as_deref(), &format!("before {name}"));
    }

    let value = match name {
        "gesta_brief" => tool_brief(&conn, root),
        "gesta_fix" => tool_fix(&conn, root, &args),
        "gesta_grep" => tool_grep(&conn, root, &args),
        "gesta_status" => tool_status(&conn),
        "gesta_log" => tool_log(&conn, &args),
        "gesta_read_file" => tool_read_file(&conn, &args),
        "gesta_ls" => tool_ls(&conn, &args),
        "gesta_blame" => tool_blame(&conn, &args),
        "gesta_diff" => tool_diff(&conn, root, &args),
        "gesta_merge_conflicts" => tool_merge_conflicts(&conn, root, &args),
        "gesta_create_changeset" => tool_create_changeset(&conn, root, &args),
        "gesta_commit" => tool_commit(&conn, &args),
        "gesta_branch_list" => tool_branch_list(&conn),
        "gesta_branch_create" => tool_branch_create(&conn, &args),
        "gesta_branch_switch" => tool_branch_switch(&conn, root, &args),
        "gesta_stash_save" => tool_stash_save(&conn, root, &args),
        "gesta_stash_list" => tool_stash_list(&conn),
        "gesta_stash_pop" => tool_stash_pop(&conn, root, &args),
        "gesta_undo" => tool_undo(&conn, root, &args),
        "gesta_redo" => tool_redo(&conn, root),
        "gesta_ops" => tool_ops(&conn, &args),
        "gesta_history" => tool_history(&conn, &args),
        "gesta_checkpoint" => tool_checkpoint(&conn, root, &args),
        "gesta_checkpoint_list" => tool_checkpoint_list(&conn, &args),
        "gesta_checkpoint_restore" => tool_checkpoint_restore(&conn, root, &args),
        other => return Err((-32602, format!("unknown tool: {}", other))),
    }
    .map_err(|e| {
        // A missing or malformed argument is the caller's fault and JSON-RPC has a code for it. A
        // client that receives -32603 cannot tell "my request was wrong" from "the server broke",
        // and the two lead to opposite decisions: fix the call, or stop and report a fault.
        if e.starts_with(PARAM_ERROR) {
            (-32602, e.trim_start_matches(PARAM_ERROR).to_string())
        } else {
            (-32603, e)
        }
    })?;

    // Every tool result carries the schema version, so a client can refuse one it does not
    // know instead of reading fields by the wrong names and running on quietly wrong data.
    let value = match value {
        Json::Obj(mut m) => {
            m.entry("schema".to_string())
                .or_insert_with(|| Json::str(crate::cli::SCHEMA_VERSION));
            Json::Obj(m)
        }
        other => other,
    };

    // MCP wraps every tool result in a content array. The JSON is also returned
    // as text so a model that only reads `content` still sees the data.
    let text = value.render();
    Ok(Json::obj(vec![
        (
            "content",
            Json::arr(vec![Json::obj(vec![
                ("type", Json::str("text")),
                ("text", Json::str(text)),
            ])]),
        ),
        ("structuredContent", value),
        ("isError", Json::Bool(false)),
    ]))
}

/// The CLI bridge: run one tool through the same dispatch as the stdio server, then return the
/// structured value. The MCP envelope stays at the protocol boundary; a shell caller gets data.
pub fn call_for_cli(root: &Path, name: &str, args: &Json) -> ZResult<Json> {
    let params = Json::obj(vec![("name", Json::str(name)), ("arguments", args.clone())]);
    match call_tool(root, &params) {
        Ok(value) => field(&value, "structuredContent")
            .cloned()
            .ok_or_else(|| crate::bad("tool returned no structured content".to_string())),
        Err((_, message)) => Err(crate::bad(message)),
    }
}

fn arg_str(args: &Json, key: &str) -> Option<String> {
    field(args, key)
        .and_then(json::as_str)
        .map(|s| s.to_string())
}

fn tool_brief(conn: &Connection, root: &Path) -> Result<Json, String> {
    let b = crate::cli::brief::brief(conn, root).map_err(|e| e.to_string())?;
    Ok(crate::cli::brief::to_json(&b))
}

fn tool_fix(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let stash = field(args, "stash")
        .and_then(json::as_bool)
        .unwrap_or(false);
    let fixed = crate::cli::brief::fix_with(
        conn,
        root,
        crate::cli::brief::Options {
            stash_uncommitted: stash,
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(crate::cli::brief::fixed_to_json(&fixed))
}

fn tool_grep(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let needle = field(args, "pattern")
        .and_then(json::as_str)
        .ok_or("params: gesta_grep needs a pattern".to_string())?;
    let history = field(args, "history")
        .and_then(json::as_bool)
        .unwrap_or(false);
    let word = field(args, "word").and_then(json::as_bool).unwrap_or(false);
    let ignore_case = field(args, "ignore_case")
        .and_then(json::as_bool)
        .unwrap_or(false);
    let path = field(args, "path").and_then(json::as_str);

    let pattern =
        crate::support::grep::Pattern::new(needle, ignore_case, word).map_err(|e| e.to_string())?;
    let hits = if history {
        crate::support::grep::search_history(conn, &pattern, path, 5000)
    } else {
        crate::support::grep::search_worktree(conn, root, &pattern, path)
    }
    .map_err(|e| e.to_string())?;

    Ok(Json::obj(vec![
        ("count", Json::int(hits.len() as i64)),
        (
            "hits",
            Json::arr(
                hits.iter()
                    .map(|h| {
                        Json::obj(vec![
                            ("path", Json::str(h.path.clone())),
                            ("line", Json::int(h.line as i64)),
                            ("rev", Json::str(h.rev.clone())),
                            ("text", Json::str(h.text.clone())),
                        ])
                    })
                    .collect(),
            ),
        ),
    ]))
}

fn tool_status(conn: &Connection) -> Result<Json, String> {
    let branch = current_branch(conn).map_err(|e| e.to_string())?;
    let head = branch_head(conn, &branch).map_err(|e| e.to_string())?;

    let pending: Vec<Json> = {
        let mut stmt = conn
            .prepare("SELECT id, message, author, created_at FROM changesets WHERE status='pending' ORDER BY created_at, rowid")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Json::obj(vec![
                    ("id", Json::str(r.get::<_, String>(0)?)),
                    ("message", Json::str(r.get::<_, String>(1)?)),
                    ("author", Json::str(r.get::<_, String>(2)?)),
                    ("created_at", Json::int(r.get::<_, i64>(3)?)),
                ]))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?
    };

    let tracked = {
        let mut stmt = conn
            .prepare("SELECT COUNT(DISTINCT path) FROM file_versions")
            .map_err(|e| e.to_string())?;
        stmt.query_row([], |r| r.get::<_, i64>(0)).unwrap_or(0)
    };

    Ok(Json::obj(vec![
        ("branch", Json::str(branch)),
        ("head", head.map(Json::str).unwrap_or(Json::Null)),
        ("pending_changesets", Json::arr(pending)),
        ("tracked_paths", Json::int(tracked)),
    ]))
}

fn tool_log(conn: &Connection, args: &Json) -> Result<Json, String> {
    let limit = field(args, "limit")
        .and_then(json::as_i64)
        .unwrap_or(20)
        .clamp(1, 1000);
    // The branch parameter is honoured here (#318). The schema advertised it and this function
    // never read it: the query had no WHERE at all, so a client that asked for one branch's log got
    // every branch's changesets interleaved, newest first across the repository. Filtering the
    // output by branch afterwards would be wrong too, because `LIMIT` would already have been spent
    // on rows the caller did not ask for.
    //
    // Reachability, not the head chain alone: a merge keeps both parents, so a changeset that only
    // a sideline mentions still belongs to this branch's history. `reachable_from` walks both
    // parents, which is the same set `gesta log` shows for a branch.
    let branch = match arg_str(args, "branch") {
        Some(b) => b,
        None => current_branch(conn).map_err(|e| e.to_string())?,
    };
    let reachable: std::collections::HashSet<String> = crate::store::reachable_from(conn, &branch)
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    let mut stmt = conn
        .prepare(
            "SELECT id, message, author, created_at, status FROM changesets
             ORDER BY created_at DESC, rowid DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let (id, message, author, created_at, status) = row.map_err(|e| e.to_string())?;
        if !reachable.contains(&id) {
            continue;
        }
        out.push(Json::obj(vec![
            ("id", Json::str(id)),
            ("message", Json::str(message)),
            ("author", Json::str(author)),
            ("created_at", Json::int(created_at)),
            ("status", Json::str(status)),
        ]));
        // The limit is applied after the filter, so a branch with a short history returns its
        // whole history rather than the intersection of `limit` arbitrary rows with it.
        if out.len() as i64 >= limit {
            break;
        }
    }
    // An object, not a bare list: the JSON contract says every MCP tool result names its schema,
    // and a list cannot hold a key. The CLI keeps the bare array because `jq '.[0]'` is the pipe
    // people write; a protocol caller has no such pipe and an MCP client that validates
    // `structuredContent` rejects anything that is not an object.
    Ok(crate::cli::envelope("changesets", out))
}

fn tool_ls(conn: &Connection, args: &Json) -> Result<Json, String> {
    let rev = match arg_str(args, "rev") {
        Some(r) => r,
        None => current_branch(conn).map_err(|e| e.to_string())?,
    };
    let cs = crate::store::resolve_rev(conn, &rev)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no such branch, tag or changeset: {}", rev))?;
    let mut tree: Vec<(String, String)> = crate::store::tree_at(conn, &cs)
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    tree.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(prefix) = arg_str(args, "path") {
        let p = crate::normalise(&prefix);
        let p = p.trim_end_matches('/');
        tree.retain(|(path, _)| path == p || path.starts_with(&format!("{}/", p)));
    }
    Ok(Json::obj(vec![
        (
            "files",
            Json::arr(tree.iter().map(|(p, _)| Json::str(p.clone())).collect()),
        ),
        ("count", Json::int(tree.len() as i64)),
        ("rev", Json::str(rev)),
    ]))
}

fn tool_read_file(conn: &Connection, args: &Json) -> Result<Json, String> {
    let path = arg_str(args, "path").ok_or("params: read_file needs a path")?;
    let rev = match arg_str(args, "rev") {
        Some(r) => r,
        None => current_branch(conn).map_err(|e| e.to_string())?,
    };
    let cs = crate::store::resolve_rev(conn, &rev)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no such branch, tag or changeset: {}", rev))?;
    let hash = hash_at_point(conn, &path, &cs)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} does not exist at {}", path, rev))?;
    let content = get_object(conn, &hash).map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![
        ("path", Json::str(path)),
        ("rev", Json::str(rev)),
        ("changeset", Json::str(cs)),
        ("hash", Json::str(hash)),
        ("content", Json::str(content)),
    ]))
}

fn tool_blame(conn: &Connection, args: &Json) -> Result<Json, String> {
    let path = arg_str(args, "path").ok_or("params: blame needs a path")?;
    // The same contract as the CLI: a path whose blame an import left owed is built before the
    // first answer, so the tool never reports "no blame data" for a committed file.
    crate::repo::blame::ensure_blame(conn, &path).map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT b.start_line, b.end_line, b.changeset_id, c.author FROM blame_ranges b
             LEFT JOIN changesets c ON c.id = b.changeset_id WHERE b.path = ?1 ORDER BY b.start_line",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([&path], |r| {
            Ok(Json::obj(vec![
                ("line", Json::int(r.get::<_, i64>(0)?)),
                ("end_line", Json::int(r.get::<_, i64>(1)?)),
                ("changeset", Json::str(r.get::<_, String>(2)?)),
                ("author", Json::str(r.get::<_, String>(3)?)),
            ]))
        })
        .map_err(|e| e.to_string())?;
    let out = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    if out.is_empty() {
        return Err(format!("no blame data for {}", path));
    }
    Ok(Json::obj(vec![
        ("path", Json::str(path)),
        ("lines", Json::arr(out)),
    ]))
}

fn tool_diff(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    match arg_str(args, "changeset") {
        Some(id) => {
            let files = repo::changeset_diff(conn, &id).map_err(|e| e.to_string())?;
            let renames = history::detect_renames(conn, &id, 0.5).unwrap_or_default();
            Ok(Json::obj(vec![
                ("changeset", Json::str(id)),
                (
                    "files",
                    Json::arr(
                        files
                            .into_iter()
                            .map(|(path, removed, added)| {
                                Json::obj(vec![
                                    ("path", Json::str(path)),
                                    (
                                        "removed",
                                        Json::arr(removed.into_iter().map(Json::str).collect()),
                                    ),
                                    (
                                        "added",
                                        Json::arr(added.into_iter().map(Json::str).collect()),
                                    ),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "renames",
                    Json::arr(
                        renames
                            .into_iter()
                            .map(|r| {
                                Json::obj(vec![
                                    ("from", Json::str(r.from)),
                                    ("to", Json::str(r.to)),
                                    ("similarity", Json::Float(r.similarity)),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]))
        }
        None => {
            let branch = current_branch(conn).map_err(|e| e.to_string())?;
            let d = repo::diff_worktree(conn, root, &branch).map_err(|e| e.to_string())?;
            Ok(Json::obj(vec![
                ("branch", Json::str(branch)),
                (
                    "added",
                    Json::arr(d.added.into_iter().map(Json::str).collect()),
                ),
                (
                    "modified",
                    Json::arr(d.modified.into_iter().map(Json::str).collect()),
                ),
                (
                    "deleted",
                    Json::arr(d.deleted.into_iter().map(Json::str).collect()),
                ),
                ("unchanged", Json::int(d.unchanged as i64)),
            ]))
        }
    }
}

fn tool_merge_conflicts(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let source = arg_str(args, "source").ok_or("params: merge_conflicts needs a source branch")?;
    let target = match arg_str(args, "target") {
        Some(t) => t,
        None => current_branch(conn).map_err(|e| e.to_string())?,
    };
    let reports = repo::merge_preview(conn, root, &source, &target).map_err(|e| e.to_string())?;
    Ok(crate::repo::conflict::reports_to_json(&reports))
}

fn tool_create_changeset(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let message = arg_str(args, "message").ok_or("params: create_changeset needs a message")?;
    let author = arg_str(args, "author").unwrap_or_else(|| "agent".to_string());
    match store::with_retry(|| repo::create_changeset(conn, root, &message, &author))
        .map_err(|e| e.to_string())?
    {
        None => Ok(Json::obj(vec![
            ("created", Json::Bool(false)),
            ("reason", Json::str("working tree matches the branch head")),
        ])),
        Some(cs) => Ok(Json::obj(vec![
            ("created", Json::Bool(true)),
            ("id", Json::str(cs.id)),
            (
                "files",
                Json::arr(
                    cs.files
                        .into_iter()
                        .map(|(path, old, _)| {
                            Json::obj(vec![
                                ("path", Json::str(path)),
                                (
                                    "kind",
                                    Json::str(if old.is_none() { "added" } else { "modified" }),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "deleted",
                Json::arr(cs.deleted.into_iter().map(Json::str).collect()),
            ),
        ])),
    }
}

fn tool_branch_list(conn: &Connection) -> Result<Json, String> {
    let current = current_branch(conn).map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT name, head, created_at FROM branches ORDER BY created_at")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Json::obj(vec![
                ("name", Json::str(r.get::<_, String>(0)?)),
                (
                    "head",
                    match r.get::<_, Option<String>>(1)? {
                        Some(h) => Json::str(h),
                        None => Json::Null,
                    },
                ),
                ("created_at", Json::int(r.get::<_, i64>(2)?)),
            ]))
        })
        .map_err(|e| e.to_string())?;
    let branches = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![
        ("current", Json::str(current)),
        ("branches", Json::arr(branches)),
    ]))
}

fn tool_branch_create(conn: &Connection, args: &Json) -> Result<Json, String> {
    let name = arg_str(args, "name").ok_or("params: branch_create needs a name")?;
    let from = match arg_str(args, "from") {
        Some(f) => f,
        None => current_branch(conn).map_err(|e| e.to_string())?,
    };
    let out = crate::cli::branch_create(conn, &name, &from).map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![
        ("name", Json::str(out.name)),
        ("from", Json::str(out.from)),
        ("head", out.head.map(Json::str).unwrap_or(Json::Null)),
        ("created", Json::Bool(out.created)),
    ]))
}

fn tool_branch_switch(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let name = arg_str(args, "name").ok_or("params: branch_switch needs a name")?;
    let out = crate::cli::branch_switch(conn, root, &name).map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![
        ("current", Json::str(out.current)),
        (
            "previous",
            out.previous.map(Json::str).unwrap_or(Json::Null),
        ),
        ("head", out.head.map(Json::str).unwrap_or(Json::Null)),
        ("written", Json::int(out.written as i64)),
        ("removed", Json::int(out.removed as i64)),
    ]))
}

fn tool_stash_save(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let message = arg_str(args, "message").unwrap_or_else(|| "wip".to_string());
    let author = arg_str(args, "author").unwrap_or_else(|| "agent".to_string());
    let paths: Vec<String> = match field(args, "paths") {
        Some(Json::Arr(items)) => items
            .iter()
            .filter_map(json::as_str)
            .map(|s| s.to_string())
            .collect(),
        _ => Vec::new(),
    };
    let (id, files) = crate::repo::stash::save_paths(conn, root, &message, &author, &paths)
        .map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![
        ("id", Json::int(id)),
        ("files", Json::int(files as i64)),
    ]))
}

fn tool_stash_list(conn: &Connection) -> Result<Json, String> {
    let stashes = crate::repo::stash::list(conn).map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![(
        "stashes",
        Json::arr(
            stashes
                .into_iter()
                .map(|s| {
                    Json::obj(vec![
                        ("id", Json::int(s.id)),
                        ("message", Json::str(s.message)),
                        ("created_at", Json::int(s.created_at)),
                        ("files", Json::int(s.files.len() as i64)),
                    ])
                })
                .collect(),
        ),
    )]))
}

fn tool_stash_pop(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let id = field(args, "id").and_then(json::as_i64);
    let (stash, written, blocked) = crate::repo::stash::pop(conn, root, id).map_err(state_error)?;
    Ok(Json::obj(vec![
        ("id", Json::int(stash.id)),
        ("written", Json::int(written as i64)),
        (
            "blocked",
            Json::arr(blocked.into_iter().map(Json::str).collect()),
        ),
    ]))
}

fn tool_undo(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let keep = field(args, "keep").and_then(json::as_bool).unwrap_or(false);
    let message = crate::support::ops::undo_with(conn, root, keep).map_err(state_error)?;
    Ok(Json::obj(vec![("message", Json::str(message))]))
}

fn tool_redo(conn: &Connection, root: &Path) -> Result<Json, String> {
    let message = crate::support::ops::redo(conn, root).map_err(state_error)?;
    Ok(Json::obj(vec![("message", Json::str(message))]))
}

/// One path's versions, from the same query the command prints.
fn tool_history(conn: &Connection, args: &Json) -> Result<Json, String> {
    let path = arg_str(args, "path").ok_or("params: history needs a path")?;
    crate::cli::cmd_history::history_json(conn, &path).map_err(|e| e.to_string())
}

fn tool_ops(conn: &Connection, args: &Json) -> Result<Json, String> {
    let limit = field(args, "limit").and_then(json::as_i64).unwrap_or(20);
    let limit = limit.clamp(1, 500) as usize;
    let ops = crate::support::ops::list(conn, limit).map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![(
        "operations",
        Json::arr(
            ops.into_iter()
                .map(|o| {
                    Json::obj(vec![
                        ("id", Json::int(o.id)),
                        ("kind", Json::str(o.kind)),
                        ("target", o.target.map(Json::str).unwrap_or(Json::Null)),
                        ("detail", o.detail.map(Json::str).unwrap_or(Json::Null)),
                        ("created_at", Json::int(o.created_at)),
                    ])
                })
                .collect(),
        ),
    )]))
}

/// The tools that write the worktree or move the head. A checkpoint is taken before each of them.
const WRITE_TOOLS: &[&str] = &[
    "gesta_fix",
    "gesta_commit",
    "gesta_branch_switch",
    "gesta_stash_save",
    "gesta_stash_pop",
    "gesta_undo",
    "gesta_redo",
];

fn tool_checkpoint(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let note = arg_str(args, "note").unwrap_or_default();
    let session = arg_str(args, "session").or_else(|| std::env::var("GESTA_SESSION").ok());
    let made =
        repo::checkpoint::save(conn, root, session.as_deref(), &note).map_err(|e| e.to_string())?;
    Ok(match made {
        Some(cp) => Json::obj(vec![("checkpoint", checkpoint_json(&cp))]),
        None => Json::obj(vec![
            ("checkpoint", Json::Null),
            ("reason", Json::str("nothing to record")),
        ]),
    })
}

fn tool_checkpoint_list(conn: &Connection, args: &Json) -> Result<Json, String> {
    let session = arg_str(args, "session");
    let rows = repo::checkpoint::list(conn, session.as_deref()).map_err(|e| e.to_string())?;
    let all: Vec<Json> = rows.iter().map(checkpoint_json).collect();
    Ok(Json::obj(vec![("checkpoints", Json::arr(all))]))
}

fn tool_checkpoint_restore(conn: &Connection, root: &Path, args: &Json) -> Result<Json, String> {
    let id = field(args, "id")
        .and_then(json::as_i64)
        .ok_or("params: checkpoint restore needs an id")?;
    let (cp, written) = repo::checkpoint::restore(conn, root, id).map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![
        ("restored", checkpoint_json(&cp)),
        ("files", Json::int(written as i64)),
    ]))
}

fn checkpoint_json(cp: &repo::checkpoint::Checkpoint) -> Json {
    Json::obj(vec![
        ("id", Json::int(cp.id)),
        (
            "session",
            cp.session.clone().map(Json::str).unwrap_or(Json::Null),
        ),
        ("branch", Json::str(&cp.branch)),
        ("head", cp.head.clone().map(Json::str).unwrap_or(Json::Null)),
        ("note", Json::str(&cp.note)),
        ("files", Json::int(cp.files as i64)),
        ("created_at", Json::int(cp.created_at)),
    ])
}

fn tool_commit(conn: &Connection, args: &Json) -> Result<Json, String> {
    let id = arg_str(args, "id").ok_or("params: commit needs an id")?;
    let n = store::with_retry(|| repo::commit_one(conn, &id)).map_err(|e| e.to_string())?;
    let branch = current_branch(conn).map_err(|e| e.to_string())?;
    Ok(Json::obj(vec![
        ("id", Json::str(id)),
        ("committed", Json::Bool(n > 0)),
        ("files", Json::int(n as i64)),
        ("branch", Json::str(branch)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_repo(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("zf_mcp_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // The database lives inside the repository directory, so that directory has
        // to exist before open_db, exactly as `gesta init` would leave it.
        std::fs::create_dir_all(crate::repo_dir(&d)).unwrap();
        let conn = store::open_db(&d).unwrap();
        store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name,head,created_at,from_branch) VALUES('main',NULL,0,NULL)",
            [],
        )
        .unwrap();
        store::set_state(&conn, "current_branch", "main").unwrap();
        d
    }

    fn rpc(root: &Path, text: &str) -> Json {
        handle_line(root, text).expect("expected a response")
    }

    /// A tool that cannot act because the repository has nothing to act on is the caller's cue to fix
    /// the call, not a server fault. The CLI has said so for longer than this surface existed:
    /// `gesta undo` with nothing to undo exits 2 (`Code::Usage`), and so do `stash pop` and `redo`.
    ///
    /// Three tools dropped that when they translated the error with `.map_err(|e| e.to_string())`,
    /// which loses the code, so all three answered **-32603** - the code a client reads as "the server
    /// broke, stop and report a fault". Measured before the fix, on an empty repository:
    ///
    ///     gesta_undo: -32603   gesta_stash_pop: -32603   gesta_redo: -32603
    ///
    /// -32602 is what they answer now, and `gesta_grep` with no pattern joined them: it was the one
    /// argument error built without the `params:` prefix the dispatcher keys on.
    #[test]
    fn a_tool_with_nothing_to_act_on_answers_invalid_params_not_server_fault() {
        let d = tmp_repo("stateerr");
        for tool in ["gesta_undo", "gesta_stash_pop", "gesta_redo", "gesta_grep"] {
            let req = format!(
                r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"{tool}","arguments":{{}}}}}}"#
            );
            let resp = rpc(&d, &req);
            let err = field(&resp, "error").expect("an error");
            let code = field(err, "code").and_then(json::as_i64).unwrap_or(0);
            assert_eq!(
                code, -32602,
                "{tool} must answer invalid params, not -32603; got {resp:?}"
            );
        }
    }

    #[test]
    fn initialize_reports_the_protocol_and_identity() {
        let d = tmp_repo("init");
        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        );
        let result = field(&r, "result").unwrap();
        assert_eq!(
            json::as_str(field(result, "protocolVersion").unwrap()),
            Some(PROTOCOL_VERSION)
        );
        let info = field(result, "serverInfo").unwrap();
        assert_eq!(json::as_str(field(info, "name").unwrap()), Some("gesta"));
        assert_eq!(
            json::as_str(field(result, "resultType").unwrap()),
            Some("complete")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tools_list_returns_every_tool_with_a_schema() {
        let d = tmp_repo("list");
        let r = rpc(&d, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        let tools = match field(field(&r, "result").unwrap(), "tools").unwrap() {
            Json::Arr(items) => items.clone(),
            _ => panic!("tools must be an array"),
        };
        assert!(
            tools.len() >= 7,
            "expected the full tool set, got {}",
            tools.len()
        );
        for t in &tools {
            assert!(field(t, "name").is_some());
            assert!(field(t, "inputSchema").is_some());
        }
        let names: Vec<String> = tools
            .iter()
            .filter_map(|t| match field(t, "name") {
                Some(Json::Str(s)) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert!(
            names.iter().any(|n| n == "gesta_history"),
            "the history tool is missing from a set of {}",
            names.len()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_history_tool_answers_with_the_shape_the_command_prints() {
        // Same query as `history --json`, reached over the protocol: a client that reads `versions`
        // here and `versions` from the command must not have to know which it is holding.
        let d = tmp_repo("history-tool");
        let v = call_for_cli(
            &d,
            "gesta_history",
            &Json::obj(vec![("path", Json::str("a.txt"))]),
        )
        .unwrap();
        assert!(field(&v, "versions").is_some(), "no versions in {v:?}");
        assert!(field(&v, "rename_chain").is_some());
        assert_eq!(field(&v, "path"), Some(&Json::str("a.txt")));

        // A path that was never committed is an empty history, not a failure: the command answers the
        // same way, and an agent asking about a new file should not get an error it has to special-case.
        let missing = call_for_cli(
            &d,
            "gesta_history",
            &Json::obj(vec![("path", Json::str("never.txt"))]),
        );
        assert!(missing.is_ok(), "an unknown path must answer, not fail");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_branch_stash_and_undo_tools_act_on_the_repository() {
        let d = tmp_repo("action-tools");
        std::fs::write(d.join("a.txt"), "one\n").unwrap();

        let created = call_for_cli(
            &d,
            "gesta_branch_create",
            &Json::obj(vec![("name", Json::str("feat"))]),
        )
        .unwrap();
        assert!(matches!(
            field(&created, "created").unwrap(),
            Json::Bool(true)
        ));
        let listed = call_for_cli(&d, "gesta_branch_list", &Json::obj(vec![])).unwrap();
        match field(&listed, "branches").unwrap() {
            Json::Arr(items) => assert_eq!(items.len(), 2),
            _ => panic!("branches must be an array"),
        }

        let stashed = call_for_cli(
            &d,
            "gesta_stash_save",
            &Json::obj(vec![("message", Json::str("wip"))]),
        )
        .unwrap();
        assert_eq!(json::as_i64(field(&stashed, "files").unwrap()), Some(1));
        let stashes = call_for_cli(&d, "gesta_stash_list", &Json::obj(vec![])).unwrap();
        match field(&stashes, "stashes").unwrap() {
            Json::Arr(items) => assert_eq!(items.len(), 1),
            _ => panic!("stashes must be an array"),
        }
        let popped = call_for_cli(&d, "gesta_stash_pop", &Json::obj(vec![])).unwrap();
        assert_eq!(json::as_i64(field(&popped, "written").unwrap()), Some(1));

        let undone = call_for_cli(&d, "gesta_undo", &Json::obj(vec![])).unwrap();
        assert!(json::as_str(field(&undone, "message").unwrap())
            .unwrap()
            .contains("undid"));
        let redone = call_for_cli(&d, "gesta_redo", &Json::obj(vec![])).unwrap();
        assert!(json::as_str(field(&redone, "message").unwrap())
            .unwrap()
            .contains("redid"));
        let ops = call_for_cli(&d, "gesta_ops", &Json::obj(vec![("limit", Json::int(5))])).unwrap();
        match field(&ops, "operations").unwrap() {
            Json::Arr(items) => assert!(!items.is_empty()),
            _ => panic!("operations must be an array"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tools_carry_annotations_a_client_can_trust() {
        let d = tmp_repo("annotations");
        let r = rpc(&d, r#"{"jsonrpc":"2.0","id":12,"method":"tools/list"}"#);
        let tools = match field(field(&r, "result").unwrap(), "tools").unwrap() {
            Json::Arr(items) => items.clone(),
            _ => panic!("tools must be an array"),
        };
        let find = |name: &str| {
            tools
                .iter()
                .find(|t| json::as_str(field(t, "name").unwrap()) == Some(name))
                .unwrap()
        };
        let status = field(find("gesta_status"), "annotations").unwrap();
        assert!(matches!(
            field(status, "readOnlyHint").unwrap(),
            Json::Bool(true)
        ));
        assert!(matches!(
            field(status, "openWorldHint").unwrap(),
            Json::Bool(false)
        ));
        let commit = field(find("gesta_commit"), "annotations").unwrap();
        assert!(matches!(
            field(commit, "readOnlyHint").unwrap(),
            Json::Bool(false)
        ));
        assert!(matches!(
            field(commit, "destructiveHint").unwrap(),
            Json::Bool(true)
        ));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_catalog_pages_rather_than_dropping_tools() {
        let all: Vec<Json> = (0..10)
            .map(|n| Json::obj(vec![("name", Json::str(format!("t{}", n)))]))
            .collect();
        let (first, next) = page_tools(&all, None);
        assert_eq!(first.len(), PAGE_TOOLS);
        assert_eq!(next.as_deref(), Some("8"));
        let (second, next) = page_tools(&all, next.as_deref());
        assert_eq!(second.len(), 2);
        assert!(next.is_none());
    }

    #[test]
    fn a_resource_read_returns_the_file_at_head() {
        let d = tmp_repo("resource");
        std::fs::write(d.join("a.txt"), "hello resource\n").unwrap();
        let conn = store::open_db(&d).unwrap();
        repo::create_changeset(&conn, &d, "add", "t").unwrap();
        let pending: String = conn
            .query_row(
                "SELECT id FROM changesets WHERE status='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        repo::commit_one(&conn, &pending).unwrap();
        drop(conn);

        let templates = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":13,"method":"resources/templates/list"}"#,
        );
        let list = field(field(&templates, "result").unwrap(), "resourceTemplates").unwrap();
        assert_eq!(
            match list {
                Json::Arr(items) => items.len(),
                _ => 0,
            },
            3
        );

        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":14,"method":"resources/read","params":{"uri":"gesta://head/a.txt"}}"#,
        );
        let contents = field(field(&r, "result").unwrap(), "contents").unwrap();
        let first = match contents {
            Json::Arr(items) => &items[0],
            _ => panic!("contents"),
        };
        assert_eq!(
            json::as_str(field(first, "text").unwrap()),
            Some("hello resource\n")
        );

        let bad = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":15,"method":"resources/read","params":{"uri":"gesta://head/../etc/passwd"}}"#,
        );
        assert_eq!(
            json::as_i64(field(field(&bad, "error").unwrap(), "code").unwrap()),
            Some(-32602)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_resource_read_carries_a_key_that_moves_only_when_the_bytes_do() {
        let d = tmp_repo("cachekey");
        let commit = |text: &str| {
            std::fs::write(d.join("a.txt"), text).unwrap();
            let conn = store::open_db(&d).unwrap();
            repo::create_changeset(&conn, &d, "edit", "t").unwrap();
            let pending: String = conn
                .query_row(
                    "SELECT id FROM changesets WHERE status='pending'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            repo::commit_one(&conn, &pending).unwrap();
            pending
        };
        let key_at = |uri: &str| {
            let msg = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{{"uri":"{}"}}}}"#,
                uri
            );
            let r = rpc(&d, &msg);
            let result = field(&r, "result").unwrap();
            let item = match field(result, "contents").unwrap() {
                Json::Arr(items) => items[0].clone(),
                _ => panic!("contents"),
            };
            let meta = field(&item, "_meta").unwrap();
            (
                json::as_str(field(meta, "gesta/blob").unwrap())
                    .unwrap()
                    .to_string(),
                json::as_str(field(meta, "gesta/changeset").unwrap())
                    .unwrap()
                    .to_string(),
                json::as_i64(field(result, "ttlMs").unwrap()).unwrap(),
            )
        };
        let first = commit("one\n");
        let one = key_at("gesta://head/a.txt");
        // The same head, read twice, is the same key: a client can keep the file and move on.
        assert_eq!(one, key_at("gesta://head/a.txt"));
        assert_eq!(one.1, first);
        assert_eq!(one.2, 0, "head moves, so it is revalidated on every read");

        let second = commit("two\n");
        let two = key_at("gesta://head/a.txt");
        assert_ne!(one.0, two.0, "the bytes changed, so the key changed");
        assert_eq!(two.1, second);

        // A changeset is immutable: the old key still answers for the old changeset, and the
        // answer may be held for an hour.
        let old = key_at(&format!("gesta://changeset/{}/a.txt", first));
        assert_eq!(old.0, one.0);
        assert_eq!(old.1, first);
        assert_eq!(old.2, 3_600_000);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_subscription_reports_a_file_once_when_it_changes() {
        let d = tmp_repo("watch");
        let commit = |name: &str, text: &str| {
            std::fs::write(d.join(name), text).unwrap();
            let conn = store::open_db(&d).unwrap();
            repo::create_changeset(&conn, &d, "edit", "t").unwrap();
            let pending: String = conn
                .query_row(
                    "SELECT id FROM changesets WHERE status='pending'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            repo::commit_one(&conn, &pending).unwrap();
        };
        commit("a.txt", "one\n");

        let mut watch = WatchList::default();
        let answer = handle_line_with(
            &d,
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/subscribe","params":{"uri":"gesta://head/a.txt"}}"#,
            &mut watch,
        )
        .unwrap();
        assert!(field(&answer, "result").is_some(), "subscribe answers");
        assert_eq!(watch.len(), 1);
        assert!(updates(&d, &mut watch).is_empty(), "nothing moved yet");

        // A commit that rewrites the file is one update. A second pass over the same store is not.
        commit("a.txt", "two\n");
        let notes = updates(&d, &mut watch);
        assert_eq!(notes.len(), 1);
        assert_eq!(
            json::as_str(field(&notes[0], "method").unwrap()).unwrap(),
            "notifications/resources/updated"
        );
        let params = field(&notes[0], "params").unwrap();
        assert_eq!(
            json::as_str(field(params, "uri").unwrap()).unwrap(),
            "gesta://head/a.txt"
        );
        assert!(updates(&d, &mut watch).is_empty(), "one update per change");

        // A commit that leaves the watched bytes alone is not an update: the client would learn
        // nothing, so the signal stays quiet.
        commit("b.txt", "unrelated\n");
        assert!(updates(&d, &mut watch).is_empty());

        handle_line_with(
            &d,
            r#"{"jsonrpc":"2.0","id":2,"method":"resources/unsubscribe","params":{"uri":"gesta://head/a.txt"}}"#,
            &mut watch,
        )
        .unwrap();
        assert_eq!(watch.len(), 0);
        commit("a.txt", "three\n");
        assert!(updates(&d, &mut watch).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_subscription_to_a_path_that_is_not_there_is_refused_at_the_call() {
        let d = tmp_repo("watchmiss");
        std::fs::write(d.join("a.txt"), "one\n").unwrap();
        let conn = store::open_db(&d).unwrap();
        repo::create_changeset(&conn, &d, "init", "t").unwrap();
        let pending: String = conn
            .query_row(
                "SELECT id FROM changesets WHERE status='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        repo::commit_one(&conn, &pending).unwrap();
        drop(conn);
        let mut watch = WatchList::default();
        let answer = handle_line_with(
            &d,
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/subscribe","params":{"uri":"gesta://head/nope.txt"}}"#,
            &mut watch,
        )
        .unwrap();
        assert!(field(&answer, "error").is_some());
        assert_eq!(watch.len(), 0, "a refused subscription is not remembered");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_branch_resource_keeps_an_encoded_slash_in_its_name() {
        assert_eq!(
            parse_resource_uri("gesta://branch/feature%2Fx/a.txt").unwrap(),
            ("feature/x".to_string(), "a.txt".to_string())
        );
        assert!(parse_resource_uri("gesta://head/../etc/passwd").is_err());
    }

    #[test]
    fn the_cli_bridge_uses_the_same_dispatch_as_the_server() {
        let d = tmp_repo("bridge");
        let value = call_for_cli(&d, "gesta_status", &Json::obj(vec![])).unwrap();
        assert_eq!(json::as_str(field(&value, "branch").unwrap()), Some("main"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_notification_gets_no_response() {
        let d = tmp_repo("notif");
        assert!(handle_line(
            &d,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        )
        .is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unknown_method_is_a_jsonrpc_error() {
        let d = tmp_repo("bad");
        let r = rpc(&d, r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#);
        let err = field(&r, "error").unwrap();
        assert_eq!(json::as_i64(field(err, "code").unwrap()), Some(-32601));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn malformed_json_is_reported_not_crashed() {
        let d = tmp_repo("malformed");
        let r = rpc(&d, "{not json");
        let err = field(&r, "error").unwrap();
        assert_eq!(json::as_i64(field(err, "code").unwrap()), Some(-32700));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn status_on_an_empty_repository() {
        let d = tmp_repo("status");
        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"gesta_status","arguments":{}}}"#,
        );
        let sc = field(field(&r, "result").unwrap(), "structuredContent").unwrap();
        assert_eq!(json::as_str(field(sc, "branch").unwrap()), Some("main"));
        assert!(matches!(field(sc, "head").unwrap(), Json::Null));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn create_then_commit_through_the_tool_interface() {
        let d = tmp_repo("commit");
        std::fs::write(d.join("a.txt"), "hello\n").unwrap();

        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"gesta_create_changeset","arguments":{"message":"first","author":"tester"}}}"#,
        );
        let sc = field(field(&r, "result").unwrap(), "structuredContent").unwrap();
        let id = json::as_str(field(sc, "id").unwrap()).unwrap().to_string();

        let call = format!(
            r#"{{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{{"name":"gesta_commit","arguments":{{"id":"{}"}}}}}}"#,
            id
        );
        let r = rpc(&d, &call);
        let sc = field(field(&r, "result").unwrap(), "structuredContent").unwrap();
        assert!(matches!(field(sc, "committed").unwrap(), Json::Bool(true)));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn read_file_returns_content_without_a_working_copy() {
        let d = tmp_repo("read");
        std::fs::write(d.join("a.txt"), "line one\n").unwrap();
        let conn = store::open_db(&d).unwrap();
        repo::create_changeset(&conn, &d, "add", "t").unwrap();
        let pending: String = conn
            .query_row(
                "SELECT id FROM changesets WHERE status='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        repo::commit_one(&conn, &pending).unwrap();
        drop(conn);
        std::fs::remove_file(d.join("a.txt")).unwrap();

        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"gesta_read_file","arguments":{"path":"a.txt"}}}"#,
        );
        let sc = field(field(&r, "result").unwrap(), "structuredContent").unwrap();
        assert_eq!(
            json::as_str(field(sc, "content").unwrap()),
            Some("line one\n")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn blame_tool_returns_ordered_ranges_and_changeset_authors() {
        let d = tmp_repo("blame_ranges");
        let conn = store::open_db(&d).unwrap();
        conn.execute_batch(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch)
             VALUES('cs-first', 'first', 'First Author', 0, 'committed', NULL, NULL, 'main'),
                   ('cs-second', 'second', 'Second Author', 1, 'committed', 'cs-first', NULL, 'main');
             INSERT INTO blame_ranges(path, start_line, end_line, changeset_id)
             VALUES('a.txt', 9, 12, 'cs-second'), ('a.txt', 1, 8, 'cs-first'),
                   ('other.txt', 1, 2, 'cs-second');",
        )
        .unwrap();
        drop(conn);
        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"gesta_blame","arguments":{"path":"a.txt"}}}"#,
        );
        assert!(field(&r, "error").is_none(), "{}", r.render());
        let result = field(&r, "result").unwrap();
        let sc = field(result, "structuredContent").unwrap();
        assert_eq!(json::as_str(field(sc, "path").unwrap()), Some("a.txt"));
        let Json::Arr(lines) = field(sc, "lines").unwrap() else {
            panic!("blame lines must be an array");
        };
        assert_eq!(lines.len(), 2);
        for (row, start, end, changeset, author) in [
            (&lines[0], 1, 8, "cs-first", "First Author"),
            (&lines[1], 9, 12, "cs-second", "Second Author"),
        ] {
            assert_eq!(json::as_i64(field(row, "line").unwrap()), Some(start));
            assert_eq!(json::as_i64(field(row, "end_line").unwrap()), Some(end));
            assert_eq!(
                json::as_str(field(row, "changeset").unwrap()),
                Some(changeset)
            );
            assert_eq!(json::as_str(field(row, "author").unwrap()), Some(author));
        }
        assert!(matches!(field(result, "isError"), Some(Json::Bool(false))));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn blame_tool_keeps_missing_path_refusal() {
        let d = tmp_repo("blame_missing");
        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"gesta_blame","arguments":{"path":"missing.txt"}}}"#,
        );
        let error = field(&r, "error").unwrap();
        assert_eq!(
            json::as_str(field(error, "message").unwrap()),
            Some("no blame data for missing.txt")
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn an_unknown_tool_is_rejected() {
        let d = tmp_repo("unknown");
        let r = rpc(
            &d,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
        );
        assert!(field(&r, "error").is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn every_declared_tool_is_dispatchable() {
        // A tool listed but not dispatched would be a silent trap for a client.
        let declared: Vec<String> = match tool_definitions() {
            Json::Arr(items) => items
                .iter()
                .filter_map(|t| {
                    field(t, "name")
                        .and_then(json::as_str)
                        .map(|s| s.to_string())
                })
                .collect(),
            _ => Vec::new(),
        };
        let d = tmp_repo("dispatch");
        for name in declared {
            let call = format!(
                r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"{}","arguments":{{}}}}}}"#,
                name
            );
            let r = rpc(&d, &call);
            if let Some(err) = field(&r, "error") {
                let msg = json::as_str(field(err, "message").unwrap()).unwrap_or("");
                assert!(
                    !msg.contains("unknown tool"),
                    "{} is declared but not dispatched",
                    name
                );
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn the_tail_of_an_overlong_line_is_not_parsed_as_a_message() {
        // #319: the bounded read stopped inside the overlong line and left the rest in the stream. The
        // next round read that tail and parsed it as a message in its own right, so text the client
        // wrote as a continuation could arrive as a valid request.
        //
        // The remainder here is a well-formed JSON-RPC call on purpose: if draining is missing, the
        // tail is exactly the thing that would be executed.
        let tail = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n";
        let stream = format!("{}{}", "x".repeat(1000), tail);
        let mut reader = std::io::BufReader::new(stream.as_bytes());

        // Consume the overlong line's first part the way the loop does, then drain.
        let mut head = Vec::new();
        reader
            .by_ref()
            .take(500)
            .read_until(b'\n', &mut head)
            .unwrap();
        assert!(
            head.last() != Some(&b'\n'),
            "the bounded read must stop inside the line for this test to mean anything"
        );

        drain_to_newline(&mut reader).unwrap();

        // Nothing of the tail may be left to read.
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut reader, &mut rest).unwrap();
        assert!(
            rest.is_empty(),
            "the drained tail must not be readable as a message; left: {rest:?}"
        );
    }
    #[test]
    fn the_log_lists_only_the_branch_that_was_asked_for() {
        // #318: the tool schema advertised `branch`, tool_log never read it, and the query had no
        // WHERE at all. A client asking for one branch's log got every branch's changesets, newest
        // first across the repository.
        //
        // Two branches with interleaved timestamps, so an unfiltered query returns rows from both
        // and a filter that runs after LIMIT would return the wrong set rather than the wrong order.
        let d = tmp_repo("log-branch");
        let conn = store::open_db(&d).unwrap();
        conn.execute(
            "INSERT INTO branches(name,head,created_at,from_branch) VALUES('side',NULL,0,'main')",
            [],
        )
        .unwrap();
        // main: m1 at t=10, m2 at t=40.  side: s1 at t=20, s2 at t=30.  side is cut from m1.
        for (id, parent, branch, at) in [
            ("m1", None, "main", 10i64),
            ("s1", Some("m1"), "side", 20),
            ("s2", Some("s1"), "side", 30),
            ("m2", Some("m1"), "main", 40),
        ] {
            conn.execute(
                "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,?1,'a',?2,'committed',?3,?4)",
                rusqlite::params![id, at, parent, branch],
            )
            .unwrap();
        }
        store::set_branch_head(&conn, "side", "s2").unwrap();
        store::set_branch_head(&conn, "main", "m2").unwrap();

        let ids_for = |b: &str| -> Vec<String> {
            let args = Json::obj(vec![("branch", Json::str(b))]);
            let out = tool_log(&conn, &args).expect("the log must answer");
            // `tool_log` answers the envelope every MCP tool answers (`docs/json-contract.md`), so
            // the rows sit under `changesets`. This test is about which rows the branch filter
            // keeps, so it reads the rows and nothing else.
            let items: Vec<Json> = match field(&out, "changesets") {
                Some(Json::Arr(items)) => items.to_vec(),
                other => panic!("expected a changesets array, got {:?}", other),
            };
            items
                .into_iter()
                .filter_map(|i| match field(&i, "id") {
                    Some(Json::Str(s)) => Some(s.clone()),
                    _ => None,
                })
                .collect()
        };

        assert_eq!(
            ids_for("main"),
            vec!["m2".to_string(), "m1".to_string()],
            "main's log must hold main's changesets, newest first"
        );
        // `side` was cut from `m1`, so `m1` IS in side's history - the same set `git log side`
        // shows. What must not appear is `m2`, which side never saw. An unfiltered query returns
        // all four, so this still fails without the filter.
        assert_eq!(
            ids_for("side"),
            vec!["s2".to_string(), "s1".to_string(), "m1".to_string()],
            "side's log must hold side's history, which is its own changesets plus the shared root"
        );
        assert_ne!(
            ids_for("main"),
            ids_for("side"),
            "the two branches must not report the same history"
        );

        // The limit is spent after the filter, not before it: asking main for one row must return
        // main's newest, not whichever row happened to be newest across both branches.
        let args = Json::obj(vec![("branch", Json::str("main")), ("limit", Json::int(1))]);
        let out = tool_log(&conn, &args).expect("the log must answer");
        let items: Vec<Json> = match field(&out, "changesets") {
            Some(Json::Arr(items)) => items.to_vec(),
            other => panic!("expected a changesets array, got {:?}", other),
        };
        assert_eq!(
            field(&out, "count"),
            Some(&Json::Int(1)),
            "the envelope must count the rows the limit left"
        );
        let first = items
            .into_iter()
            .find_map(|i| match field(&i, "id") {
                Some(Json::Str(s)) => Some(s.clone()),
                _ => None,
            })
            .expect("one row");
        assert_eq!(
            first, "m2",
            "a limit of one must return main's newest, not the newest across the repository"
        );

        let _ = std::fs::remove_dir_all(&d);
    }
}
